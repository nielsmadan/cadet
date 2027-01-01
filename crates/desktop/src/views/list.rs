use cadet_registry::BackendKind;
use gpui::{
    AnyElement, App, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, ScrollHandle, StatefulInteractiveElement as _, Styled as _, WeakEntity, accesskit, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::input::{Input, InputState};
use gpui_component::{h_flex, v_flex};
use gpui_shortcutkit::action::ShortcutAction as _;

use crate::list_items::{FIELD_CHIP_MAX_WIDTH, ListItems, ListPart, ROW_GAP};
use crate::remote::{ProblemKind, RemoteNotice, format_synced};
use crate::service::{ProjectSnapshot, TaskRow};
use crate::shortcuts::{AppAction, CTX_APP, ShortcutRuntime};
use crate::state::{AppModel, NavTarget, SmartView, TaskGroup};
use crate::theme::CadetPalette;
use crate::views::a11y::{
    accessible_button, accessible_disclosure, accessible_heading, accessible_label_node,
    accessible_primary_button, accessible_toggle, activates_task_row, focus_ring,
    interactive_control, live_alert, live_status,
};
use crate::views::field_display_name;
use crate::views::glyphs::{
    due_color, format_due_label, kbd_hint, priority_label, priority_list_mark,
    project_backend_pill_for, project_monogram, state_status_category, status_glyph, svg_icon,
    task_status_category,
};
use crate::window::CadetWindow;

pub struct ListViewProps<'a> {
    pub model: &'a AppModel,
    pub items: &'a ListItems,
    pub width: f32,
    pub palette: &'a CadetPalette,
    pub search_input: &'a Entity<InputState>,
    pub scroll_handle: &'a ScrollHandle,
    pub today: jiff::civil::Date,
    pub active_requests: usize,
    pub notices: &'a [String],
    pub root_focused: bool,
    pub shortcuts: &'a ShortcutRuntime,
    pub weak: WeakEntity<CadetWindow>,
    pub cx: &'a App,
}

fn task_word(count: usize) -> &'static str {
    if count == 1 { "task" } else { "tasks" }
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
        items,
        width,
        palette,
        search_input,
        scroll_handle,
        today,
        active_requests,
        notices,
        root_focused,
        shortcuts,
        weak,
        cx,
    } = props;

    let groups = model.visible_groups();
    let total_visible: usize = groups.iter().map(|g| g.tasks.len()).sum();

    let header = render_header(
        model,
        total_visible,
        active_requests,
        palette,
        shortcuts,
        &weak,
        cx,
    );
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
        let fields_beside_title = items.fields_fit_beside_title(width, &model.snapshot.projects);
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
                        root_focused,
                        model,
                        items,
                        fields_beside_title,
                        today,
                        palette,
                        &weak,
                    ));
                }
            }
        }
        div()
            .id("cadet-task-list-scroll")
            .role(Role::List)
            .aria_label("Tasks")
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
    shortcuts: &ShortcutRuntime,
    weak: &WeakEntity<CadetWindow>,
    cx: &App,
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
                .filter(|p| p.can_undo && model.undo_block(&p.project.id).is_none())
                .map(|p| {
                    (
                        p.project.id.clone(),
                        p.display_name(),
                        p.project.backend == BackendKind::Remote,
                    )
                });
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
                    model.project_is_cadet_remote(id),
                )
            });
            let undo_proj = proj
                .filter(|p| p.can_undo && model.undo_block(&p.project.id).is_none())
                .map(|p| {
                    (
                        p.project.id.clone(),
                        p.display_name(),
                        p.project.backend == BackendKind::Remote,
                    )
                });
            (
                project_monogram(id, prefix, palette.is_dark, 18.),
                name,
                backend,
                undo_proj,
            )
        }
    };

    let undo_shortcut = shortcuts.primary_shortcut_label(CTX_APP, AppAction::Undo.id(), cx);
    let refresh_shortcut = shortcuts.primary_shortcut_label(CTX_APP, AppAction::Refresh.id(), cx);
    let new_shortcut = shortcuts.primary_shortcut_label(CTX_APP, AppAction::NewTask.id(), cx);
    let is_read_only = match &model.nav {
        NavTarget::Project(id) => model.is_read_only(id),
        NavTarget::Smart(_) => false,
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
                    accessible_heading("list-view-heading", 1, title)
                        .min_w_0()
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary),
                )
                .child(
                    div()
                        .id("list-view-count")
                        .role(Role::Label)
                        .aria_value(format!("{count} {}", task_word(count)))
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
                .when_some(
                    project_backend,
                    |el, (backend, remote_storage, show_unknown_storage)| {
                        el.child(project_backend_pill_for(
                            backend,
                            remote_storage,
                            show_unknown_storage,
                            palette,
                            true,
                        ))
                    },
                )
                .when(is_read_only, |el| {
                    el.child(
                        accessible_label_node("list-header-readonly-badge", "Read-only")
                            .flex_shrink_0()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(palette.surface_elevated)
                            .text_size(px(11.))
                            .text_color(palette.text_muted),
                    )
                }),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(6.))
                .items_center()
                .when(active_requests > 0, |el| {
                    el.child(
                        live_status("list-syncing-status", "Syncing…")
                            .text_size(px(11.))
                            .text_color(palette.text_muted),
                    )
                })
                .when_some(undo_project, |el, (proj_id, proj_name, is_remote)| {
                    el.child(
                        accessible_button(
                            h_flex().id("list-undo-btn"),
                            if is_remote {
                                format!("Undo your last remote change in {proj_name}")
                            } else {
                                format!("Undo last change in {proj_name}")
                            },
                            true,
                            palette,
                            move |_, cx| {
                                let _ = weak_undo.update(cx, |this, cx| {
                                    this.request_undo_project(proj_id.clone(), cx);
                                });
                            },
                        )
                        .when_some(undo_shortcut.clone(), |el, key| el.aria_keyshortcuts(key))
                        .h(px(26.))
                        .px(px(8.))
                        .gap(px(4.))
                        .items_center()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .hover(|s| s.bg(palette.surface_hover))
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
                    accessible_button(
                        h_flex().id("list-refresh-btn"),
                        "Refresh workspace",
                        true,
                        palette,
                        move |_, cx| {
                            let _ = weak_refresh.update(cx, |this, cx| {
                                this.request_refresh_workspace(cx);
                            });
                        },
                    )
                    .when_some(refresh_shortcut, |el, key| el.aria_keyshortcuts(key))
                    .size(px(26.))
                    .items_center()
                    .justify_center()
                    .rounded(px(5.))
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.surface_elevated)
                    .hover(|s| s.bg(palette.surface_hover))
                    .child(svg_icon(
                        "icons/refresh-cw.svg",
                        12.,
                        palette.text_secondary,
                    )),
                )
                .child(
                    accessible_primary_button(
                        h_flex().id("list-new-task-btn"),
                        "New task",
                        true,
                        palette,
                        move |window, cx| {
                            let _ = weak_new.update(cx, |this, cx| {
                                this.open_quick_create(window, cx);
                            });
                        },
                    )
                    .when_some(new_shortcut, |el, key| el.aria_keyshortcuts(key))
                    .h(px(26.))
                    .px(px(8.))
                    .gap(px(5.))
                    .items_center()
                    .rounded(px(5.))
                    .bg(palette.accent)
                    .hover(|s| s.bg(palette.accent_hover))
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
    let (priority_text, priority_aria) = match &model.filter.priority {
        Some(p) => {
            let label = priority_label(p);
            (
                format!("Priority: {label}"),
                format!("Filter by priority: {label}"),
            )
        }
        None => (
            "Priority".to_string(),
            "Filter by priority: All".to_string(),
        ),
    };
    let (tag_text, tag_aria) = match &model.filter.tag {
        Some(tag) => (format!("#{tag}"), format!("Filter by tag: #{tag}")),
        None => ("Tag".to_string(), "Filter by tag: All".to_string()),
    };

    let weak_elig = weak.clone();
    let weak_done = weak.clone();
    let weak_prio = weak.clone();
    let weak_tag = weak.clone();
    let weak_clear = weak.clone();
    let weak_esc = weak.clone();

    h_flex()
        .id("list-filter-bar")
        .role(Role::Toolbar)
        .aria_label("Task filters")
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
                .child(filter_toggle_pill(
                    "filter-eligible",
                    "Eligible",
                    "Filter eligible tasks only",
                    model.filter.eligible_only,
                    palette,
                    move |_, cx| {
                        let _ = weak_elig.update(cx, |this, cx| {
                            this.toggle_eligible_filter(cx);
                        });
                    },
                ))
                .when(is_project_view, |el| {
                    el.child(filter_toggle_pill(
                        "filter-show-done",
                        "Show Done",
                        "Show finished tasks",
                        model.filter.show_terminal,
                        palette,
                        move |_, cx| {
                            let _ = weak_done.update(cx, |this, cx| {
                                this.toggle_show_terminal_filter(cx);
                            });
                        },
                    ))
                })
                .child(filter_cycle_pill(
                    "filter-priority",
                    priority_text,
                    priority_aria,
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
                        el.child(filter_cycle_pill(
                            "filter-tag",
                            tag_text,
                            tag_aria,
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
                        accessible_button(
                            div().id("filter-clear-btn"),
                            "Clear filters",
                            true,
                            palette,
                            move |window, cx| {
                                let _ = weak_clear.update(cx, |this, cx| {
                                    this.clear_filters(window, cx);
                                });
                            },
                        )
                        .px(px(6.))
                        .py(px(3.))
                        .rounded(px(5.))
                        .text_size(px(12.))
                        .text_color(palette.text_muted)
                        .hover(|s| s.text_color(palette.text_primary).bg(palette.surface_hover))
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
                        .role(Role::SearchInput)
                        .aria_label("Filter tasks")
                        .cleanable(true)
                        .prefix(svg_icon("icons/search.svg", 13., palette.text_muted))
                        .suffix(kbd_hint("/", palette)),
                ),
        )
        .into_any_element()
}

fn style_filter_pill(
    el: gpui::Stateful<gpui::Div>,
    active: bool,
    palette: &CadetPalette,
    label: impl Into<String>,
) -> AnyElement {
    el.h(px(24.))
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
        .child(label.into())
        .into_any_element()
}

fn filter_toggle_pill(
    id: &'static str,
    label: &'static str,
    aria_label: &'static str,
    active: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    style_filter_pill(
        accessible_toggle(div().id(id), aria_label, active, true, palette, on_click),
        active,
        palette,
        label,
    )
}

fn filter_cycle_pill(
    id: &'static str,
    label: String,
    aria_label: String,
    active: bool,
    palette: &CadetPalette,
    on_click: impl Fn(&mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    style_filter_pill(
        accessible_button(div().id(id), aria_label, true, palette, on_click),
        active,
        palette,
        label,
    )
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
            "banner-registry-error",
            format!("Registry error: {err}"),
            true,
            None,
            palette,
        ));
    }

    if let Some(err) = &model.snapshot.sources_error {
        banners.push(banner_box(
            "banner-sources-error",
            format!("Sources: {err}"),
            true,
            None,
            palette,
        ));
    }

    for (idx, msg) in notices.iter().enumerate() {
        banners.push(banner_box(
            &format!("banner-notice-{idx}"),
            msg.clone(),
            false,
            None,
            palette,
        ));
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

    if let NavTarget::Project(id) = &model.nav
        && model.is_read_only(id)
        && model.remote_problem(id).is_none()
    {
        banners.push(banner_box(
            &format!("banner-readonly-{id}"),
            "This source is read-only — editing is disabled.".into(),
            false,
            None,
            palette,
        ));
    }

    let partial_sources: Vec<(&str, Option<&str>)> = match &model.nav {
        NavTarget::Project(id) => model
            .project_snapshot(id)
            .and_then(|proj| proj.project.source.as_deref())
            .and_then(|name| model.source_state(name))
            .filter(|state| state.source.completeness.is_partial())
            .map(|state| {
                (
                    state.source.name.as_str(),
                    state.source.completeness.reason(),
                )
            })
            .into_iter()
            .collect(),
        NavTarget::Smart(_) => model
            .sources
            .iter()
            .filter(|state| state.source.completeness.is_partial())
            .map(|state| {
                (
                    state.source.name.as_str(),
                    state.source.completeness.reason(),
                )
            })
            .collect(),
    };
    for (name, reason) in partial_sources {
        let detail = reason.map(|r| format!(" ({r})")).unwrap_or_default();
        banners.push(banner_box(
            &format!("banner-partial-listing-{name}"),
            format!("{name} returned a partial project listing{detail}. Cached projects and checkpoints are preserved."),
            false,
            None,
            palette,
        ));
    }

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
            banners.push(banner_box(
                &format!("banner-project-error-{}", proj.project.id),
                msg,
                true,
                None,
                palette,
            ));
        }

        let adopt_btn = (proj.project.backend == BackendKind::Markdown
            && proj.pending_adoption > 0)
            .then(|| {
                let proj_id = proj.project.id.clone();
                let count = proj.pending_adoption;
                let weak_adopt = weak.clone();
                accessible_button(
                    div().id(format!("adopt-pending-{proj_id}")),
                    format!("Adopt {count} pending notes in {name}"),
                    true,
                    palette,
                    move |_, cx| {
                        let _ = weak_adopt.update(cx, |this, cx| {
                            this.request_adopt_pending(proj_id.clone(), cx);
                        });
                    },
                )
                .flex_shrink_0()
                .h(px(22.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(palette.warning.alpha(0.18))
                .border_1()
                .border_color(palette.warning.alpha(0.5))
                .flex()
                .items_center()
                .text_size(px(11.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text_primary)
                .hover(|s| s.bg(palette.warning.alpha(0.28)))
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
            banners.push(banner_box(
                &format!("banner-project-warnings-{}", proj.project.id),
                msg,
                false,
                adopt_btn,
                palette,
            ));
        } else if adopt_btn.is_some() {
            banners.push(banner_box(
                &format!("banner-project-adopt-{}", proj.project.id),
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
    let is_error = notice.problem.needs_settings()
        || matches!(
            notice.problem.kind,
            ProblemKind::Failed | ProblemKind::AccessLost | ProblemKind::ProjectDeleted
        );
    let accent = if is_error {
        palette.danger
    } else {
        palette.warning
    };
    let opens_settings = notice.source.is_some() && notice.problem.needs_settings();
    let weak = weak.clone();
    let source = notice.source;
    let project_id = notice.project_id;
    let notice_key = match (source.as_deref(), project_id.as_deref()) {
        (Some(s), Some(p)) => format!("source-{s}-project-{p}"),
        (Some(s), None) => format!("source-{s}"),
        (None, Some(p)) => format!("project-{p}"),
        (None, None) => "unknown".to_string(),
    };
    let aria_label = if opens_settings {
        let target = source.as_deref().unwrap_or("");
        format!("Open settings for {target}")
    } else if let Some(p) = project_id.as_deref() {
        format!("Try again for {p}")
    } else if let Some(s) = source.as_deref() {
        format!("Try again for {s}")
    } else {
        "Try again".to_string()
    };
    let button = accessible_button(
        div().id(format!("remote-notice-{notice_key}")),
        aria_label,
        true,
        palette,
        move |_, cx| {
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
        },
    )
    .flex_shrink_0()
    .h(px(22.))
    .px(px(8.))
    .rounded(px(4.))
    .bg(accent.alpha(0.18))
    .border_1()
    .border_color(accent.alpha(0.5))
    .flex()
    .items_center()
    .text_size(px(11.))
    .font_weight(FontWeight::MEDIUM)
    .text_color(palette.text_primary)
    .hover(|s| s.bg(accent.alpha(0.28)))
    .child(if opens_settings {
        "Open Settings"
    } else {
        "Try Again"
    })
    .into_any_element();
    banner_box(
        &format!("banner-remote-{notice_key}"),
        message,
        is_error,
        Some(button),
        palette,
    )
}

pub fn banner_box(
    id: &str,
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
    let msg_id = format!("{id}-message");
    let message_node = if is_error {
        live_alert(msg_id, message)
    } else {
        live_status(msg_id, message)
    }
    .flex_1()
    .min_w_0()
    .text_size(px(12.))
    .text_color(palette.text_primary);
    h_flex()
        .id(id.to_string())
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
                .child(message_node),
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
    let count = group.tasks.len();
    let aria_label = format!("{}, {count} {}", group.label, task_word(count));

    accessible_disclosure(
        h_flex().id(format!("group-header-{}", group.id)),
        aria_label,
        !collapsed,
        true,
        palette,
        move |_, cx| {
            let _ = weak_toggle.update(cx, |this, cx| {
                this.toggle_group(&group_id, cx);
            });
        },
    )
    .h(px(28.))
    .w_full()
    .flex_shrink_0()
    .px(px(16.))
    .gap(px(6.))
    .items_center()
    .bg(palette.canvas)
    .border_b_1()
    .border_color(palette.border_subtle)
    .hover(|s| s.bg(palette.surface_hover.alpha(0.5)))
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
            .child(count.to_string()),
    )
    .into_any_element()
}

fn field_chip(
    uid: &str,
    name: &str,
    label: &str,
    value: &str,
    palette: &CadetPalette,
) -> AnyElement {
    let selector = format!("task-field-{uid}-{name}");
    h_flex()
        .debug_selector(move || selector)
        .min_w_0()
        .max_w(px(FIELD_CHIP_MAX_WIDTH))
        .overflow_hidden()
        .px(px(6.))
        .py(px(2.))
        .gap(px(4.))
        .rounded(px(4.))
        .bg(palette.surface_elevated)
        .border_1()
        .border_color(palette.border_subtle)
        .text_size(px(11.))
        .line_height(px(13.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(palette.text_muted)
                .child(format!("{label}:")),
        )
        .child(
            div()
                .flex_shrink_0()
                .max_w(px(120.))
                .truncate()
                .text_color(palette.text_primary)
                .child(value.to_string()),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_task_row(
    row: &TaskRow,
    is_selected: bool,
    root_focused: bool,
    model: &AppModel,
    items: &ListItems,
    fields_beside_title: bool,
    today: jiff::civil::Date,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let project = model.project_snapshot(&row.project_id);
    let cfg = project.and_then(|p| p.config.as_ref());
    let category = task_status_category(row, cfg);
    let task_ref = AppModel::task_ref(row);
    let key_aria = super::sync::task_key_accessible_name(&row.summary.key);
    let has_number = row.summary.key.number != 0;
    let shows_key = items.shows(ListPart::Key) || !has_number;
    let status_subject = if !has_number || !shows_key {
        row.summary.title.as_str()
    } else {
        key_aria.as_str()
    };
    let waiting_status =
        super::sync::task_waiting_label(model, &row.project_id, &row.summary.uid, project);
    let waiting = super::sync::task_waiting(
        model,
        &row.project_id,
        &row.summary.uid,
        project,
        || format!("list-sync-{}", row.summary.uid),
        palette,
    );
    let tags: &[String] = if items.shows(ListPart::Tags) {
        &row.summary.tags
    } else {
        &[]
    };
    let visible_tags = tags.iter().take(3).cloned().collect::<Vec<_>>();
    let extra_tags = tags.len().saturating_sub(3);
    let field_values = items.values(row);
    let field_chips: Vec<AnyElement> = field_values
        .iter()
        .map(|(name, value)| {
            field_chip(
                &row.summary.uid,
                name,
                field_display_name(cfg, name),
                value,
                palette,
            )
        })
        .collect();
    let (inline_chips, chips_below) = if fields_beside_title {
        (field_chips, Vec::new())
    } else {
        (Vec::new(), field_chips)
    };
    let has_line_below = !chips_below.is_empty();

    let weak_click = weak.clone();
    let ref_click = task_ref.clone();
    let weak_a11y = weak.clone();
    let ref_a11y = task_ref.clone();
    let weak_status = weak.clone();
    let ref_status = task_ref;
    let can_change_state = model
        .capability_block(&row.project_id, cadet_core::Capability::ChangeState)
        .is_none();
    let status_id = format!("task-status-{}-{}", row.project_id, row.summary.uid);
    let is_terminal = row.is_terminal;
    let shows_prerequisites = items.shows(ListPart::Prerequisites);
    let is_blocked = shows_prerequisites && !row.waits.is_empty();
    let eligibility_unknown = shows_prerequisites && row.eligibility_unknown;
    let progress = row
        .progress
        .as_ref()
        .filter(|_| items.shows(ListPart::Progress));
    let wait_count = row.waits.len();
    let due_text = row
        .summary
        .due
        .as_deref()
        .filter(|_| items.shows(ListPart::Due))
        .map(|raw| format_due_label(raw, today));
    let due_tint = due_color(row, palette);
    let priorities = cfg
        .map(|c| &c.priorities)
        .unwrap_or_else(|| cadet_core::Priorities::standard());
    let priority = &row.summary.priority;

    let status_aria_label = if is_terminal {
        format!(
            "Change state of {status_subject}, currently {}",
            row.summary.state
        )
    } else {
        format!(
            "Mark {status_subject} done, currently {}",
            row.summary.state
        )
    };

    let mut row_aria_label = format!("{}, {}", row.summary.title, row.summary.state);
    if shows_key {
        row_aria_label.insert_str(0, &format!("{key_aria}, "));
    }
    if let Some(status) = waiting_status {
        row_aria_label.push_str(", ");
        row_aria_label.push_str(status);
    }
    if is_blocked {
        let word = if wait_count == 1 {
            "prerequisite"
        } else {
            "prerequisites"
        };
        row_aria_label.push_str(&format!(", waiting on {wait_count} {word}"));
    } else if eligibility_unknown {
        row_aria_label.push_str(", eligibility unknown");
    }
    if let Some(progress) = progress {
        row_aria_label.push_str(&format!(", {} sub-tasks done", progress.label()));
    }
    if let Some(due) = &due_text {
        if row.is_overdue && !is_terminal {
            row_aria_label.push_str(&format!(", overdue {due}"));
        } else {
            row_aria_label.push_str(&format!(", due {due}"));
        }
    }
    if items.shows(ListPart::Priority) {
        row_aria_label.push_str(&format!(", {} priority", priority_label(priority)));
    }
    if !tags.is_empty() {
        row_aria_label.push_str(&format!(", tags {}", tags.join(", ")));
    }
    for (name, value) in &field_values {
        let label = field_display_name(cfg, name);
        row_aria_label.push_str(&format!(", {label}: {value}"));
    }

    let item_id = format!("task-item-{}-{}", row.project_id, row.summary.uid);
    let row_id = format!("task-row-{}-{}", row.project_id, row.summary.uid);
    let status_button = accessible_button(
        div()
            .id(status_id.clone())
            .debug_selector(move || status_id),
        status_aria_label,
        can_change_state,
        palette,
        move |window, cx| {
            let _ = weak_status.update(cx, |this, cx| {
                if is_terminal {
                    this.select_task_for_picker(ref_status.clone(), cx);
                    this.open_state_picker(window, cx);
                } else {
                    this.request_complete_task(ref_status.clone(), cx);
                }
            });
        },
    )
    .size(px(20.))
    .flex_shrink_0()
    .rounded(px(4.))
    .flex()
    .items_center()
    .justify_center()
    .when(can_change_state, |el| {
        el.hover(|s| s.bg(palette.surface_elevated))
    })
    .when(!can_change_state, |el| el.opacity(0.45))
    .when(has_line_below, |el| el.mt(px(4.)))
    .child(status_glyph(category, palette, 14.));

    let incomplete_explanation = progress
        .filter(|p| p.counts.incomplete && !p.explanation.is_empty())
        .map(|p| p.explanation.clone());
    let title_selector = format!("task-title-{}", row.summary.uid);
    let details_selector = format!("task-details-{}", row.summary.uid);
    let title_line = h_flex()
        .w_full()
        .h(px(28.))
        .gap(px(10.))
        .items_center()
        .when(shows_key, |el| {
            el.child(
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
        })
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(7.))
                .items_center()
                .child(
                    div()
                        .debug_selector(move || title_selector)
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
                .when_some(progress, |el, progress| {
                    el.child(super::subtasks::count_badge(
                        progress,
                        palette,
                        &row.summary.uid,
                    ))
                }),
        )
        .child(
            h_flex()
                .debug_selector(move || details_selector)
                .flex_shrink_0()
                .gap(px(ROW_GAP))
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
                .children(inline_chips)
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
                .when(items.shows(ListPart::Priority), |el| {
                    el.child(priority_list_mark(priority, priorities, palette))
                }),
        );
    let task_open_button = interactive_control(
        h_flex().id(row_id.clone()).debug_selector(move || row_id),
        Role::Button,
        row_aria_label,
        true,
        focus_ring(palette.accent),
        move |event, window, cx| {
            let open_detail = activates_task_row(event);
            let _ = weak_click.update(cx, |this, cx| {
                this.select_task_row(ref_click.clone(), open_detail, window, cx);
            });
        },
    )
    .when_some(incomplete_explanation, |el, desc| el.aria_description(desc))
    .when(is_selected && root_focused, |el| {
        el.aria_active_descendant()
    })
    .on_a11y_action(accesskit::Action::Click, move |_, window, cx| {
        let _ = weak_a11y.update(cx, |this, cx| {
            this.select_task_row(ref_a11y.clone(), true, window, cx);
        });
    })
    .flex_1()
    .min_w_0()
    .px(px(4.))
    .rounded(px(4.))
    .flex()
    .flex_col()
    .child(title_line)
    .when(has_line_below, |el| {
        el.child(
            h_flex()
                .w_full()
                .flex_wrap()
                .gap(px(6.))
                .pb(px(4.))
                .when(shows_key, |el| el.pl(px(84.)))
                .children(chips_below),
        )
    });

    h_flex()
        .id(item_id)
        .role(Role::ListItem)
        .aria_selected(is_selected)
        .relative()
        .map(|el| {
            if has_line_below {
                el.min_h(px(34.)).py(px(3.)).items_start()
            } else {
                el.h(px(34.)).items_center()
            }
        })
        .w_full()
        .flex_shrink_0()
        .pl(px(16.))
        .pr(px(12.))
        .gap(px(6.))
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
        .child(status_button)
        .child(task_open_button)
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
            live_status("list-loading-status", "Loading workspace…")
                .text_size(px(13.))
                .text_color(palette.text_muted),
        )
        .into_any_element()
}

fn render_registry_error_empty(palette: &CadetPalette) -> AnyElement {
    div()
        .id("empty-registry-error")
        .role(Role::Alert)
        .aria_label("Registry unavailable")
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
                    accessible_heading("empty-registry-error-heading", 2, "Registry unavailable")
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary),
                )
                .child(
                    accessible_label_node(
                        "empty-registry-error-hint",
                        "Fix the registry configuration and press Refresh (⌘R).",
                    )
                    .text_size(px(12.))
                    .text_color(palette.text_muted),
                ),
        )
        .into_any_element()
}

fn render_no_projects_empty(palette: &CadetPalette) -> AnyElement {
    div()
        .id("empty-no-projects")
        .debug_selector(|| "empty-no-projects".to_string())
        .role(Role::Region)
        .aria_label("No projects registered")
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
                    accessible_heading("empty-no-projects-heading", 2, "No projects registered")
                        .text_size(px(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary),
                )
                .child(
                    accessible_label_node(
                        "empty-no-projects-hint",
                        "Register a Markdown folder or local database project with the Cadet CLI, then press Refresh (⌘R).",
                    )
                    .text_size(px(13.))
                    .text_color(palette.text_secondary),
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
                        .child(accessible_label_node(
                            "empty-no-projects-cmd-md",
                            "cadet project add <id> --path <path>",
                        ))
                        .child(accessible_label_node(
                            "empty-no-projects-cmd-db",
                            "cadet project add <id> --backend local-db",
                        )),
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
    let heading_text = if filtered {
        "No tasks match your filters"
    } else {
        "No tasks in this view"
    };
    let hint_text = if filtered {
        "Try adjusting search or clearing active filter pills."
    } else if is_project {
        "Press c to create a task or enable Show Done."
    } else {
        "Press c to create a task."
    };
    div()
        .id("empty-tasks-state")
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
                    live_status("empty-tasks-status", heading_text)
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_primary),
                )
                .child(
                    accessible_label_node("empty-tasks-hint", hint_text)
                        .text_size(px(12.))
                        .text_color(palette.text_muted),
                )
                .when(filtered, |el| {
                    el.child(
                        accessible_button(
                            div().id("empty-clear-filters-btn"),
                            "Clear filters",
                            true,
                            palette,
                            move |window, cx| {
                                let _ = weak_clear.update(cx, |this, cx| {
                                    this.clear_filters(window, cx);
                                });
                            },
                        )
                        .px(px(10.))
                        .py(px(5.))
                        .rounded(px(5.))
                        .border_1()
                        .border_color(palette.border)
                        .bg(palette.surface_elevated)
                        .text_size(px(12.))
                        .text_color(palette.text_primary)
                        .hover(|s| s.bg(palette.surface_hover))
                        .child("Clear Filters"),
                    )
                }),
        )
        .into_any_element()
}
