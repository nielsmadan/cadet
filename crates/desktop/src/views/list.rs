use cadet_registry::BackendKind;
use gpui::{
    AnyElement, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    ScrollHandle, StatefulInteractiveElement as _, Styled as _, WeakEntity, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::input::{Input, InputState};
use gpui_component::{h_flex, v_flex};

use crate::remote::{ProblemKind, RemoteNotice, format_synced};
use crate::service::{ProjectSnapshot, TaskRow};
use crate::state::{AppModel, NavTarget, SmartView, TaskGroup};
use crate::theme::CadetPalette;
use crate::views::glyphs::{
    clickable, due_color, format_due_label, kbd_hint, priority_label, priority_list_mark,
    project_backend_pill, project_monogram, state_status_category, status_glyph, svg_icon,
    task_status_category,
};
use crate::window::CadetWindow;

pub struct ListViewProps<'a> {
    pub model: &'a AppModel,
    pub palette: &'a CadetPalette,
    pub search_input: &'a Entity<InputState>,
    pub scroll_handle: &'a ScrollHandle,
    pub today: jiff::civil::Date,
    pub active_requests: usize,
    pub notices: &'a [String],
    pub weak: WeakEntity<CadetWindow>,
}

pub fn selected_child_index(model: &AppModel) -> Option<usize> {
    let selected = model.selected_task()?;
    let mut child_idx = 0usize;
    for group in model.visible_groups() {
        child_idx += 1;
        if model.collapsed_groups.contains(&group.id) {
            continue;
        }
        for row in &group.tasks {
            if row.project_id == selected.project_id && row.summary.uid == selected.uid {
                return Some(child_idx);
            }
            child_idx += 1;
        }
    }
    None
}

pub fn render_list_view(props: ListViewProps<'_>) -> AnyElement {
    let ListViewProps {
        model,
        palette,
        search_input,
        scroll_handle,
        today,
        active_requests,
        notices,
        weak,
    } = props;

    let groups = model.visible_groups();
    let total_visible: usize = groups.iter().map(|g| g.tasks.len()).sum();

    let header = render_header(model, total_visible, active_requests, palette, &weak);
    let filter_bar = render_filter_bar(model, search_input, palette, &weak);
    let banners = render_banners(model, notices, today, palette, &weak);

    let body: AnyElement = if !model.workspace_loaded {
        render_loading_workspace(palette)
    } else if model.snapshot.registry_error.is_some() && model.snapshot.projects.is_empty() {
        render_registry_error_empty(palette)
    } else if model.snapshot.registry_error.is_none() && model.snapshot.projects.is_empty() {
        render_no_projects_empty(palette)
    } else if groups.is_empty() {
        render_empty_tasks(model, palette, &weak)
    } else {
        let mut children: Vec<AnyElement> = Vec::new();
        for group in &groups {
            let collapsed = model.collapsed_groups.contains(&group.id);
            children.push(render_group_header(group, collapsed, model, palette, &weak));
            if !collapsed {
                for row in &group.tasks {
                    let is_selected = model.selected_task().is_some_and(|sel| {
                        sel.project_id == row.project_id && sel.uid == row.summary.uid
                    });
                    children.push(render_task_row(
                        row,
                        is_selected,
                        model,
                        today,
                        palette,
                        &weak,
                    ));
                }
            }
        }
        div()
            .id("cadet-task-list-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(scroll_handle)
            .flex()
            .flex_col()
            .children(children)
            .into_any_element()
    };

    v_flex()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .h_full()
        .bg(palette.canvas)
        .child(header)
        .child(filter_bar)
        .when(!banners.is_empty(), |el| {
            el.child(
                v_flex()
                    .flex_shrink_0()
                    .px(px(16.))
                    .pt(px(8.))
                    .pb(px(4.))
                    .gap(px(6.))
                    .children(banners),
            )
        })
        .child(body)
        .into_any_element()
}

fn render_header(
    model: &AppModel,
    count: usize,
    active_requests: usize,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let (title_icon, title, project_backend, undo_project) = match &model.nav {
        NavTarget::Smart(view) => {
            let icon_path = match view {
                SmartView::Active => "icons/inbox.svg",
                SmartView::Eligible => "icons/circle-check.svg",
                SmartView::Overdue => "icons/clock.svg",
                SmartView::All => "icons/layers.svg",
            };
            let undo_proj = model
                .last_mutated_project
                .as_deref()
                .and_then(|id| model.project_snapshot(id))
                .filter(|p| p.can_undo)
                .map(|p| p.project.id.clone());
            (
                svg_icon(icon_path, 15., palette.text_secondary).into_any_element(),
                view.label().to_string(),
                None,
                undo_proj,
            )
        }
        NavTarget::Project(id) => {
            let proj = model.project_snapshot(id);
            let name = proj.map(|p| p.display_name()).unwrap_or_else(|| id.clone());
            let prefix = proj
                .and_then(ProjectSnapshot::prefix)
                .unwrap_or(id.as_str());
            let backend = proj.map(|p| {
                (
                    p.project.backend,
                    p.remote.as_ref().and_then(|remote| remote.storage),
                )
            });
            let undo_proj = proj.filter(|p| p.can_undo).map(|p| p.project.id.clone());
            (
                project_monogram(id, prefix, palette.is_dark, 18.),
                name,
                backend,
                undo_proj,
            )
        }
    };

    let weak_new = weak.clone();
    let weak_refresh = weak.clone();
    let weak_undo = weak.clone();

    h_flex()
        .h(px(44.))
        .w_full()
        .flex_shrink_0()
        .px(px(16.))
        .border_b_1()
        .border_color(palette.border_subtle)
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            h_flex()
                .min_w_0()
                .gap(px(8.))
                .items_center()
                .child(title_icon)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child(title),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(6.))
                        .py(px(1.))
                        .rounded(px(4.))
                        .bg(palette.surface_elevated)
                        .font_family(palette.mono_font)
                        .text_size(px(11.))
                        .text_color(palette.text_muted)
                        .child(count.to_string()),
                )
                .when_some(project_backend, |el, (backend, remote_storage)| {
                    el.child(project_backend_pill(backend, remote_storage, palette, true))
                }),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .when(active_requests > 0, |el| {
                    el.child(
                        div()
                            .text_size(px(11.))
                            .text_color(palette.text_muted)
                            .child("Syncing…"),
                    )
                })
                .when_some(undo_project, |el, proj_id| {
                    el.child(
                        h_flex()
                            .id("list-undo-btn")
                            .h(px(26.))
                            .px(px(8.))
                            .gap(px(4.))
                            .items_center()
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.surface_elevated)
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_click(move |_, _, cx| {
                                let _ = weak_undo.update(cx, |this, cx| {
                                    this.request_undo_project(proj_id.clone(), cx);
                                });
                            })
                            .child(svg_icon("icons/undo-2.svg", 12., palette.text_secondary))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(palette.text_secondary)
                                    .child("Undo"),
                            ),
                    )
                })
                .child(
                    h_flex()
                        .id("list-refresh-btn")
                        .size(px(26.))
                        .items_center()
                        .justify_center()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.surface_hover))
                        .on_click(move |_, _, cx| {
                            let _ = weak_refresh.update(cx, |this, cx| {
                                this.request_refresh_workspace(cx);
                            });
                        })
                        .child(svg_icon(
                            "icons/refresh-cw.svg",
                            12.,
                            palette.text_secondary,
                        )),
                )
                .child(
                    h_flex()
                        .id("list-new-task-btn")
                        .h(px(26.))
                        .px(px(8.))
                        .gap(px(5.))
                        .items_center()
                        .rounded(px(5.))
                        .bg(palette.accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.accent_hover))
                        .on_click(move |_, window, cx| {
                            let _ = weak_new.update(cx, |this, cx| {
                                this.open_quick_create(window, cx);
                            });
                        })
                        .child(svg_icon("icons/plus.svg", 12., palette.accent_foreground))
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.accent_foreground)
                                .child("New"),
                        ),
                ),
        )
        .into_any_element()
}

fn render_filter_bar(
    model: &AppModel,
    search_input: &Entity<InputState>,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let available_tags: Vec<String> = match &model.nav {
        NavTarget::Project(id) => model.project_tags(id),
        NavTarget::Smart(_) => {
            let mut tags = std::collections::BTreeSet::new();
            for proj in &model.snapshot.projects {
                for row in &proj.tasks {
                    for tag in &row.summary.tags {
                        tags.insert(tag.clone());
                    }
                }
            }
            tags.into_iter().collect()
        }
    };

    let is_project_view = matches!(model.nav, NavTarget::Project(_));
    let priority_text = match &model.filter.priority {
        Some(p) => format!("Priority: {}", priority_label(p)),
        None => "Priority".to_string(),
    };
    let tag_text = match &model.filter.tag {
        Some(tag) => format!("#{tag}"),
        None => "Tag".to_string(),
    };

    let weak_elig = weak.clone();
    let weak_done = weak.clone();
    let weak_prio = weak.clone();
    let weak_tag = weak.clone();
    let weak_clear = weak.clone();
    let weak_esc = weak.clone();

    h_flex()
        .w_full()
        .flex_shrink_0()
        .px(px(16.))
        .py(px(8.))
        .border_b_1()
        .border_color(palette.border_subtle)
        .items_center()
        .justify_between()
        .gap(px(12.))
        .child(
            h_flex()
                .flex_wrap()
                .gap(px(6.))
                .items_center()
                .child(filter_pill(
                    "filter-eligible",
                    "Eligible",
                    model.filter.eligible_only,
                    palette,
                    move |_, cx| {
                        let _ = weak_elig.update(cx, |this, cx| {
                            this.toggle_eligible_filter(cx);
                        });
                    },
                ))
                .when(is_project_view, |el| {
                    el.child(filter_pill(
                        "filter-show-done",
                        "Show Done",
                        model.filter.show_terminal,
                        palette,
                        move |_, cx| {
                            let _ = weak_done.update(cx, |this, cx| {
                                this.toggle_show_terminal_filter(cx);
                            });
                        },
                    ))
                })
                .child(filter_pill(
                    "filter-priority",
                    priority_text,
                    model.filter.priority.is_some(),
                    palette,
                    move |_, cx| {
                        let _ = weak_prio.update(cx, |this, cx| {
                            this.cycle_priority_filter(cx);
                        });
                    },
                ))
                .when(
                    !available_tags.is_empty() || model.filter.tag.is_some(),
                    |el| {
                        let tags_for_click = available_tags.clone();
                        el.child(filter_pill(
                            "filter-tag",
                            tag_text,
                            model.filter.tag.is_some(),
                            palette,
                            move |_, cx| {
                                let _ = weak_tag.update(cx, |this, cx| {
                                    this.cycle_tag_filter(&tags_for_click, cx);
                                });
                            },
                        ))
                    },
                )
                .when(model.is_filter_active(), |el| {
                    el.child(
                        div()
                            .id("filter-clear-btn")
                            .px(px(6.))
                            .py(px(3.))
                            .rounded(px(5.))
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(palette.text_muted)
                            .hover(|s| s.text_color(palette.text_primary).bg(palette.surface_hover))
                            .on_click(move |_, window, cx| {
                                let _ = weak_clear.update(cx, |this, cx| {
                                    this.clear_filters(window, cx);
                                });
                            })
                            .child("Clear filters"),
                    )
                }),
        )
        .child(
            div()
                .id("cadet-search-wrapper")
                .w(px(230.))
                .flex_shrink_0()
                .on_key_down(move |event, window, cx| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        let _ = weak_esc.update(cx, |this, cx| {
                            this.focus_list(window, cx);
                        });
                        cx.stop_propagation();
                    }
                })
                .child(
                    Input::new(search_input)
                        .cleanable(true)
                        .prefix(svg_icon("icons/search.svg", 13., palette.text_muted))
                        .suffix(kbd_hint("/", palette)),
                ),
        )
        .into_any_element()
}

fn filter_pill(
    id: &'static str,
    label: impl Into<String>,
    active: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .h(px(24.))
        .px(px(8.))
        .rounded(px(5.))
        .border_1()
        .border_color(if active {
            palette.accent.alpha(0.55)
        } else {
            palette.border
        })
        .bg(if active {
            palette.accent_muted
        } else {
            palette.surface
        })
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(px(12.))
        .font_weight(if active {
            FontWeight::MEDIUM
        } else {
            FontWeight::NORMAL
        })
        .text_color(if active {
            palette.text_primary
        } else {
            palette.text_secondary
        })
        .hover(|s| {
            s.bg(if active {
                palette.accent_muted
            } else {
                palette.surface_hover
            })
        })
        .on_click(move |_, window, cx| on_click(window, cx))
        .child(label.into())
        .into_any_element()
}

fn render_banners(
    model: &AppModel,
    notices: &[String],
    today: jiff::civil::Date,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> Vec<AnyElement> {
    let mut banners = Vec::new();

    if let Some(err) = &model.snapshot.registry_error {
        banners.push(banner_box(
            format!("Registry error: {err}"),
            true,
            None,
            palette,
        ));
    }

    if let Some(err) = &model.snapshot.sources_error {
        banners.push(banner_box(format!("Sources: {err}"), true, None, palette));
    }

    for msg in notices {
        banners.push(banner_box(msg.clone(), false, None, palette));
    }

    let remote = match &model.nav {
        NavTarget::Project(id) => model.project_notice(id).into_iter().collect(),
        NavTarget::Smart(_) => model.remote_notices(),
    };
    banners.extend(
        remote
            .into_iter()
            .map(|notice| render_remote_notice(notice, today, palette, weak)),
    );

    let projects: Vec<&ProjectSnapshot> = match &model.nav {
        NavTarget::Project(id) => model.project_snapshot(id).into_iter().collect(),
        NavTarget::Smart(_) => model
            .snapshot
            .projects
            .iter()
            .filter(|p| p.error.is_some() || !p.warnings.is_empty() || p.pending_adoption > 0)
            .collect(),
    };

    for proj in projects {
        let name = proj.display_name();
        let is_smart = matches!(model.nav, NavTarget::Smart(_));
        if let Some(err) = &proj.error
            && model.remote_problem(&proj.project.id).is_none()
        {
            let msg = if is_smart {
                format!("{name}: {err}")
            } else {
                err.clone()
            };
            banners.push(banner_box(msg, true, None, palette));
        }

        let adopt_btn = (proj.project.backend == BackendKind::Markdown
            && proj.pending_adoption > 0)
            .then(|| {
                let proj_id = proj.project.id.clone();
                let count = proj.pending_adoption;
                let weak_adopt = weak.clone();
                div()
                    .id(format!("adopt-pending-{proj_id}"))
                    .flex_shrink_0()
                    .h(px(22.))
                    .px(px(8.))
                    .rounded(px(4.))
                    .bg(palette.warning.alpha(0.18))
                    .border_1()
                    .border_color(palette.warning.alpha(0.5))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(11.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(palette.text_primary)
                    .hover(|s| s.bg(palette.warning.alpha(0.28)))
                    .on_click(move |_, _, cx| {
                        let _ = weak_adopt.update(cx, |this, cx| {
                            this.request_adopt_pending(proj_id.clone(), cx);
                        });
                    })
                    .child(format!("Adopt {count} pending"))
                    .into_any_element()
            });

        if !proj.warnings.is_empty() {
            let joined = proj.warnings.join(" · ");
            let msg = if is_smart {
                format!("{name}: {joined}")
            } else {
                joined
            };
            banners.push(banner_box(msg, false, adopt_btn, palette));
        } else if adopt_btn.is_some() {
            banners.push(banner_box(
                format!("{name}: {} note(s) ready to adopt", proj.pending_adoption),
                false,
                adopt_btn,
                palette,
            ));
        }
    }

    banners
}

pub fn render_remote_notice(
    notice: RemoteNotice,
    today: jiff::civil::Date,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let message = match notice.synced_ms {
        Some(ms) => format!(
            "{} Showing tasks as of {}.",
            notice.message,
            format_synced(ms, today, &jiff::tz::TimeZone::system())
        ),
        None => notice.message,
    };
    let is_error = notice.problem.needs_settings() || notice.problem.kind == ProblemKind::Failed;
    let accent = if is_error {
        palette.danger
    } else {
        palette.warning
    };
    let opens_settings = notice.source.is_some() && notice.problem.needs_settings();
    let weak = weak.clone();
    let source = notice.source;
    let project_id = notice.project_id;
    let button = div()
        .id(format!(
            "remote-notice-{}",
            source.as_deref().or(project_id.as_deref()).unwrap_or("")
        ))
        .flex_shrink_0()
        .h(px(22.))
        .px(px(8.))
        .rounded(px(4.))
        .bg(accent.alpha(0.18))
        .border_1()
        .border_color(accent.alpha(0.5))
        .flex()
        .items_center()
        .cursor_pointer()
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.text_primary)
        .hover(|s| s.bg(accent.alpha(0.28)))
        .on_click(move |_, _, cx| {
            let _ = weak.update(cx, |this, cx| match (&source, &project_id) {
                (Some(name), _) if opens_settings => {
                    this.open_source_settings(Some(name.clone()), cx);
                }
                (Some(name), _) => this.refresh_source_now(name, cx),
                (None, Some(id)) => {
                    this.refresh_project_now(id, cx);
                }
                (None, None) => {}
            });
        })
        .child(if opens_settings {
            "Open Settings"
        } else {
            "Try Again"
        })
        .into_any_element();
    banner_box(message, is_error, Some(button), palette)
}

pub fn banner_box(
    message: String,
    is_error: bool,
    action: Option<AnyElement>,
    palette: &CadetPalette,
) -> AnyElement {
    let accent = if is_error {
        palette.danger
    } else {
        palette.warning
    };
    h_flex()
        .w_full()
        .px(px(10.))
        .py(px(6.))
        .gap(px(8.))
        .items_center()
        .justify_between()
        .rounded(px(6.))
        .border_1()
        .border_color(accent.alpha(0.45))
        .bg(accent.alpha(if palette.is_dark { 0.1 } else { 0.08 }))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(6.))
                .items_center()
                .child(svg_icon("icons/triangle-alert.svg", 13., accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(12.))
                        .text_color(palette.text_primary)
                        .child(message),
                ),
        )
        .when_some(action, |el, btn| el.child(btn))
        .into_any_element()
}

fn render_group_header(
    group: &TaskGroup,
    collapsed: bool,
    model: &AppModel,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let icon: AnyElement = match &model.nav {
        NavTarget::Project(id) => {
            let cfg = model.project_snapshot(id).and_then(|p| p.config.as_ref());
            let category = state_status_category(&group.label, group.is_terminal, cfg);
            status_glyph(category, palette, 13.)
        }
        NavTarget::Smart(_) => match &group.project_id {
            Some(proj_id) => {
                let prefix = model
                    .project_snapshot(proj_id)
                    .and_then(ProjectSnapshot::prefix)
                    .unwrap_or(proj_id.as_str());
                project_monogram(proj_id, prefix, palette.is_dark, 14.)
            }
            None => svg_icon("icons/clock.svg", 13., palette.due_overdue).into_any_element(),
        },
    };

    let group_id = group.id.clone();
    let weak_toggle = weak.clone();
    h_flex()
        .id(format!("group-header-{}", group.id))
        .h(px(28.))
        .w_full()
        .flex_shrink_0()
        .px(px(16.))
        .gap(px(6.))
        .items_center()
        .bg(palette.canvas)
        .border_b_1()
        .border_color(palette.border_subtle)
        .cursor_pointer()
        .hover(|s| s.bg(palette.surface_hover.alpha(0.5)))
        .on_click(move |_, _, cx| {
            let _ = weak_toggle.update(cx, |this, cx| {
                this.toggle_group(&group_id, cx);
            });
        })
        .child(svg_icon(
            if collapsed {
                "icons/chevron-right.svg"
            } else {
                "icons/chevron-down.svg"
            },
            12.,
            palette.text_muted,
        ))
        .child(icon)
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if group.is_terminal {
                    palette.text_muted
                } else {
                    palette.text_primary
                })
                .child(group.label.clone()),
        )
        .child(
            div()
                .font_family(palette.mono_font)
                .text_size(px(11.))
                .text_color(palette.text_muted)
                .child(group.tasks.len().to_string()),
        )
        .into_any_element()
}

fn render_task_row(
    row: &TaskRow,
    is_selected: bool,
    model: &AppModel,
    today: jiff::civil::Date,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let project = model.project_snapshot(&row.project_id);
    let cfg = project.and_then(|p| p.config.as_ref());
    let category = task_status_category(row, cfg);
    let task_ref = AppModel::task_ref(row);
    let waiting = super::sync::task_waiting(
        model,
        &row.project_id,
        &row.summary.uid,
        project,
        || format!("list-sync-{}", row.summary.uid),
        palette,
    );
    let visible_tags = row.summary.tags.iter().take(3).cloned().collect::<Vec<_>>();
    let extra_tags = row.summary.tags.len().saturating_sub(3);

    let weak_click = weak.clone();
    let ref_click = task_ref.clone();
    let weak_status = weak.clone();
    let ref_status = task_ref.clone();
    let editable = model.edit_block(&row.project_id).is_none();
    let status_id = format!("task-status-{}-{}", row.project_id, row.summary.uid);
    let is_terminal = row.is_terminal;
    let is_blocked = !row.waits.is_empty();
    let eligibility_unknown = row.eligibility_unknown;
    let wait_count = row.waits.len();
    let due_text = row
        .summary
        .due
        .as_deref()
        .map(|raw| format_due_label(raw, today));
    let due_tint = due_color(row, palette);
    let priorities = cfg
        .map(|c| &c.priorities)
        .unwrap_or_else(|| cadet_core::Priorities::standard());
    let priority = &row.summary.priority;

    let row_id = format!("task-row-{}-{}", row.project_id, row.summary.uid);
    h_flex()
        .id(row_id.clone())
        .debug_selector(move || row_id)
        .relative()
        .h(px(34.))
        .w_full()
        .flex_shrink_0()
        .pl(px(16.))
        .pr(px(16.))
        .gap(px(10.))
        .items_center()
        .border_b_1()
        .border_color(palette.border_subtle)
        .bg(if is_selected {
            palette.surface_selected
        } else {
            palette.canvas
        })
        .hover(|s| {
            s.bg(if is_selected {
                palette.surface_selected
            } else {
                palette.surface_hover
            })
        })
        .cursor_pointer()
        .on_click(move |event, window, cx| {
            let open_detail = event.click_count() >= 2;
            let _ = weak_click.update(cx, |this, cx| {
                this.select_task_row(ref_click.clone(), open_detail, window, cx);
            });
        })
        .when(is_selected, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(0.))
                    .bottom(px(0.))
                    .w(px(2.))
                    .bg(palette.accent),
            )
        })
        .child(
            div()
                .id(status_id.clone())
                .debug_selector(move || status_id)
                .size(px(20.))
                .flex_shrink_0()
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .map(|el| {
                    clickable(el, editable, palette.surface_elevated, move |window, cx| {
                        cx.stop_propagation();
                        let _ = weak_status.update(cx, |this, cx| {
                            if is_terminal {
                                this.select_task_row(ref_status.clone(), false, window, cx);
                                this.open_state_picker(window, cx);
                            } else {
                                this.request_complete_task(ref_status.clone(), cx);
                            }
                        });
                    })
                })
                .child(status_glyph(category, palette, 14.)),
        )
        .child(
            div()
                .flex_shrink_0()
                .w(px(74.))
                .truncate()
                .font_family(palette.mono_font)
                .text_size(px(11.5))
                .text_color(palette.text_muted)
                .child(if row.summary.key.number == 0 {
                    div()
                        .id(format!("list-number-{}", row.summary.uid))
                        .tooltip(super::sync::temporary_number_tooltip)
                        .child("◇")
                        .into_any_element()
                } else {
                    row.summary.key.to_string().into_any_element()
                }),
        )
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(7.))
                .items_center()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(if is_selected {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(if is_terminal {
                            palette.text_muted
                        } else {
                            palette.text_primary
                        })
                        .child(row.summary.title.clone()),
                )
                .when_some(row.progress.as_ref(), |el, progress| {
                    el.child(super::subtasks::count(progress, palette, &row.summary.uid))
                }),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .when_some(waiting, |el, mark| el.child(mark))
                .when(is_blocked, |el| {
                    el.child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(palette.status_blocked.alpha(0.14))
                            .border_1()
                            .border_color(palette.status_blocked.alpha(0.35))
                            .text_size(px(11.))
                            .line_height(px(13.))
                            .text_color(palette.status_blocked)
                            .child(format!("Waiting on {wait_count}")),
                    )
                })
                .when(!is_blocked && eligibility_unknown, |el| {
                    el.child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(palette.warning.alpha(0.12))
                            .border_1()
                            .border_color(palette.warning.alpha(0.35))
                            .text_size(px(11.))
                            .line_height(px(13.))
                            .text_color(palette.warning)
                            .child("Eligibility ?"),
                    )
                })
                .children(visible_tags.into_iter().map(|tag| {
                    div()
                        .px(px(6.))
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(palette.surface_elevated)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .text_size(px(11.))
                        .line_height(px(13.))
                        .text_color(palette.text_secondary)
                        .child(tag)
                }))
                .when(extra_tags > 0, |el| {
                    el.child(
                        div()
                            .px(px(4.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .bg(palette.surface_elevated)
                            .font_family(palette.mono_font)
                            .text_size(px(10.))
                            .line_height(px(12.))
                            .text_color(palette.text_muted)
                            .child(format!("+{extra_tags}")),
                    )
                })
                .when_some(due_text, |el, label| {
                    el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .font_family(palette.mono_font)
                            .text_size(px(11.))
                            .text_color(due_tint)
                            .child(label),
                    )
                })
                .child(priority_list_mark(priority, priorities, palette)),
        )
        .into_any_element()
}

fn render_loading_workspace(palette: &CadetPalette) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(24.))
        .child(
            div()
                .text_size(px(13.))
                .text_color(palette.text_muted)
                .child("Loading workspace…"),
        )
        .into_any_element()
}

fn render_registry_error_empty(palette: &CadetPalette) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(24.))
        .child(
            v_flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .child("Registry unavailable"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(palette.text_muted)
                        .child("Fix the registry configuration and press Refresh (⌘R)."),
                ),
        )
        .into_any_element()
}

fn render_no_projects_empty(palette: &CadetPalette) -> AnyElement {
    div()
        .id("empty-no-projects")
        .debug_selector(|| "empty-no-projects".to_string())
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(24.))
        .child(
            v_flex()
                .max_w(px(440.))
                .p(px(20.))
                .gap(px(10.))
                .rounded(px(8.))
                .border_1()
                .border_color(palette.border)
                .bg(palette.surface)
                .child(
                    div()
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child("No projects registered"),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(palette.text_secondary)
                        .child("Register a Markdown folder or local database project with the Cadet CLI, then press Refresh (⌘R)."),
                )
                .child(
                    v_flex()
                        .p(px(10.))
                        .gap(px(4.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(palette.border_subtle)
                        .bg(palette.canvas)
                        .font_family(palette.mono_font)
                        .text_size(px(12.))
                        .text_color(palette.text_primary)
                        .child("cadet project add <id> --path <path>")
                        .child("cadet project add <id> --backend local-db"),
                ),
        )
        .into_any_element()
}

fn render_empty_tasks(
    model: &AppModel,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let filtered = model.is_filter_active();
    let is_project = matches!(model.nav, NavTarget::Project(_));
    let weak_clear = weak.clone();
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(24.))
        .child(
            v_flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary)
                        .child(if filtered {
                            "No tasks match your filters"
                        } else {
                            "No tasks in this view"
                        }),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(palette.text_muted)
                        .child(if filtered {
                            "Try adjusting search or clearing active filter pills."
                        } else if is_project {
                            "Press c to create a task or enable Show Done."
                        } else {
                            "Press c to create a task."
                        }),
                )
                .when(filtered, |el| {
                    el.child(
                        div()
                            .id("empty-clear-filters-btn")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(5.))
                            .border_1()
                            .border_color(palette.border)
                            .bg(palette.surface_elevated)
                            .cursor_pointer()
                            .text_size(px(12.))
                            .text_color(palette.text_primary)
                            .hover(|s| s.bg(palette.surface_hover))
                            .on_click(move |_, window, cx| {
                                let _ = weak_clear.update(cx, |this, cx| {
                                    this.clear_filters(window, cx);
                                });
                            })
                            .child("Clear Filters"),
                    )
                }),
        )
        .into_any_element()
}
