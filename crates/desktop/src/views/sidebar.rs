use gpui::{
    AnyElement, App, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, v_flex};
use gpui_shortcutkit::action::ShortcutAction as _;

use crate::prefs::ThemeMode;
use crate::remote::{ProblemKind, format_synced};
use crate::service::ProjectSnapshot;
use crate::shortcuts::{AppAction, CTX_APP, ShortcutRuntime};
use crate::state::{AppModel, NavTarget, SmartView, SourceState};
use crate::theme::CadetPalette;
use crate::views::a11y::{accessible_button, accessible_label_node};
use crate::views::glyphs::{backend_pill, kbd_hint, project_prefix_pill, svg_icon};
use crate::window::CadetWindow;

pub struct SidebarProps<'a> {
    pub model: &'a AppModel,
    pub palette: &'a CadetPalette,
    pub theme_mode: ThemeMode,
    pub width: f32,
    pub today: jiff::civil::Date,
    pub shortcuts: &'a ShortcutRuntime,
    pub weak: WeakEntity<CadetWindow>,
    pub cx: &'a App,
}

fn task_word(count: usize) -> &'static str {
    if count == 1 { "task" } else { "tasks" }
}

fn project_go_action(index: usize) -> Option<AppAction> {
    match index {
        0 => Some(AppAction::GoProject1),
        1 => Some(AppAction::GoProject2),
        2 => Some(AppAction::GoProject3),
        3 => Some(AppAction::GoProject4),
        4 => Some(AppAction::GoProject5),
        5 => Some(AppAction::GoProject6),
        6 => Some(AppAction::GoProject7),
        7 => Some(AppAction::GoProject8),
        8 => Some(AppAction::GoProject9),
        _ => None,
    }
}

pub fn render_sidebar(props: SidebarProps<'_>) -> AnyElement {
    let SidebarProps {
        model,
        palette,
        theme_mode,
        width,
        today,
        shortcuts,
        weak,
        cx,
    } = props;

    let smart_items = [
        (
            SmartView::Active,
            "icons/inbox.svg",
            "G A",
            AppAction::GoActive,
        ),
        (
            SmartView::Eligible,
            "icons/circle-check.svg",
            "G E",
            AppAction::GoEligible,
        ),
        (
            SmartView::Overdue,
            "icons/clock.svg",
            "G O",
            AppAction::GoOverdue,
        ),
        (SmartView::All, "icons/layers.svg", "G L", AppAction::GoAll),
    ];

    let smart_section: Vec<_> = smart_items
        .into_iter()
        .map(|(view, icon_path, hint, action)| {
            let active = model.nav == NavTarget::Smart(view);
            let count = model.smart_view_count(view);
            let is_overdue_alert = view == SmartView::Overdue && count > 0;
            let weak_click = weak.clone();
            let shortcut = shortcuts.primary_shortcut_label(CTX_APP, action.id(), cx);
            let mut aria_label = format!("{}, {count} {}", view.label(), task_word(count));
            if active {
                aria_label.push_str(", current");
            }
            accessible_button(
                h_flex().id(format!("sidebar-smart-{}", view.key())),
                aria_label,
                true,
                palette,
                move |window, cx| {
                    let _ = weak_click.update(cx, |this, cx| {
                        this.select_nav(NavTarget::Smart(view), window, cx);
                    });
                },
            )
            .when_some(shortcut, |el, key| el.aria_keyshortcuts(key))
            .h(px(28.))
            .w_full()
            .px(px(8.))
            .gap(px(8.))
            .items_center()
            .rounded(px(6.))
            .bg(if active {
                palette.surface_selected
            } else {
                palette.sidebar
            })
            .hover(|s| {
                s.bg(if active {
                    palette.surface_selected
                } else {
                    palette.surface_hover
                })
            })
            .child(svg_icon(
                icon_path,
                14.,
                if active {
                    palette.text_primary
                } else if is_overdue_alert {
                    palette.due_overdue
                } else {
                    palette.text_secondary
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.))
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
                    .child(view.label()),
            )
            .child(kbd_hint(hint, palette))
            .child(
                div()
                    .flex_shrink_0()
                    .min_w(px(18.))
                    .text_right()
                    .font_family(palette.mono_font)
                    .text_size(px(11.))
                    .text_color(if is_overdue_alert {
                        palette.due_overdue
                    } else {
                        palette.text_muted
                    })
                    .child(count.to_string()),
            )
        })
        .collect();

    let local_rows: Vec<AnyElement> = model
        .projects()
        .enumerate()
        .filter(|(_, project)| project.project.source.is_none())
        .map(|(index, project)| {
            render_project(model, index, project, palette, shortcuts, &weak, cx)
        })
        .collect();
    let has_sources = !model.sources.is_empty();
    let source_groups: Vec<AnyElement> = model
        .sources
        .iter()
        .map(|state| render_source_group(model, state, today, palette, shortcuts, &weak, cx))
        .collect();

    let (theme_icon, theme_label) = match theme_mode {
        ThemeMode::System => ("icons/monitor.svg", "Theme: System"),
        ThemeMode::Dark => ("icons/moon.svg", "Theme: Dark"),
        ThemeMode::Light => ("icons/sun.svg", "Theme: Light"),
    };

    let legend_shortcut = shortcuts.primary_shortcut_label(CTX_APP, AppAction::ShowLegend.id(), cx);
    let prefs_shortcut =
        shortcuts.primary_shortcut_label(CTX_APP, AppAction::OpenPreferences.id(), cx);
    let theme_shortcut = shortcuts.primary_shortcut_label(CTX_APP, AppAction::CycleTheme.id(), cx);

    let weak_legend = weak.clone();
    let weak_prefs = weak.clone();
    let weak_theme = weak;

    v_flex()
        .id("cadet-sidebar")
        .role(Role::Navigation)
        .aria_label("Workspace navigation")
        .w(px(width))
        .flex_shrink_0()
        .h_full()
        .bg(palette.sidebar)
        .border_r_1()
        .border_color(palette.border_subtle)
        .child(
            v_flex()
                .flex_shrink_0()
                .px(px(8.))
                .pt(px(8.))
                .pb(px(12.))
                .gap(px(2.))
                .children(smart_section),
        )
        .child(
            v_flex()
                .flex_1()
                .min_h_0()
                .px(px(8.))
                .gap(px(2.))
                .child(
                    div()
                        .id("sidebar-projects-heading")
                        .role(Role::Heading)
                        .aria_level(2)
                        .aria_label("Projects")
                        .px(px(8.))
                        .pb(px(4.))
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_muted)
                        .child("PROJECTS"),
                )
                .child(
                    v_flex()
                        .id("sidebar-projects-scroll")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .gap(px(2.))
                        .when(
                            model.workspace_loaded
                                && model.snapshot.registry_error.is_none()
                                && local_rows.is_empty()
                                && !has_sources,
                            |el| {
                                el.child(
                                    accessible_label_node(
                                        "sidebar-no-projects",
                                        "No projects registered",
                                    )
                                    .px(px(8.))
                                    .py(px(6.))
                                    .text_size(px(12.))
                                    .text_color(palette.text_muted),
                                )
                            },
                        )
                        .children(local_rows)
                        .children(source_groups),
                ),
        )
        .child(
            v_flex()
                .flex_shrink_0()
                .border_t_1()
                .border_color(palette.border_subtle)
                .p(px(8.))
                .gap(px(2.))
                .child(footer_button(
                    "sidebar-shortcuts-btn",
                    "icons/circle-question-mark.svg",
                    "Shortcuts",
                    Some("?"),
                    legend_shortcut,
                    palette,
                    move |window, cx| {
                        let _ = weak_legend.update(cx, |this, cx| {
                            this.open_legend(window, cx);
                        });
                    },
                ))
                .child(footer_button(
                    "sidebar-prefs-btn",
                    "icons/settings.svg",
                    "Preferences",
                    Some("⌘,"),
                    prefs_shortcut,
                    palette,
                    move |_, cx| {
                        let _ = weak_prefs.update(cx, |this, cx| {
                            this.open_preferences(cx);
                        });
                    },
                ))
                .child(footer_button(
                    "sidebar-theme-btn",
                    theme_icon,
                    theme_label,
                    None,
                    theme_shortcut,
                    palette,
                    move |window, cx| {
                        let _ = weak_theme.update(cx, |this, cx| {
                            this.cycle_theme(window, cx);
                        });
                    },
                )),
        )
        .into_any_element()
}

fn render_project(
    model: &AppModel,
    index: usize,
    proj: &ProjectSnapshot,
    palette: &CadetPalette,
    shortcuts: &ShortcutRuntime,
    weak: &WeakEntity<CadetWindow>,
    cx: &App,
) -> AnyElement {
    let id = proj.project.id.clone();
    let active = model.nav == NavTarget::Project(id.clone());
    let name = proj.short_name();
    let prefix = proj.prefix().unwrap_or(id.as_str());
    let count = model.project_active_count(&id);
    let source_problem = proj
        .project
        .source
        .as_deref()
        .and_then(|name| model.source_state(name))
        .is_some_and(|state| state.problem.is_some());
    let remote_problem = model.remote_problem(&id);
    let has_problem = remote_problem.is_some();
    let is_error = proj.error.is_some() && !has_problem;
    let has_warning = is_error
        || has_problem && !source_problem
        || !proj.warnings.is_empty()
        || proj.pending_adoption > 0;
    let shortcut = project_go_action(index)
        .and_then(|a| shortcuts.primary_shortcut_label(CTX_APP, a.id(), cx));

    let mut aria_label = if prefix == name {
        format!("{name}, {count} {}", task_word(count))
    } else {
        format!("{name} ({prefix}), {count} {}", task_word(count))
    };
    if is_error {
        aria_label.push_str(", load error");
    } else if let Some(problem) = remote_problem {
        aria_label.push_str(", ");
        aria_label.push_str(problem.label());
    } else if proj.pending_adoption > 0 {
        aria_label.push_str(&format!(", {} pending to adopt", proj.pending_adoption));
    } else if !proj.warnings.is_empty() {
        aria_label.push_str(", has warnings");
    }
    if let Some(waiting) = super::sync::project_waiting_summary(model, proj) {
        aria_label.push_str(", ");
        aria_label.push_str(&waiting);
    }
    if active {
        aria_label.push_str(", current");
    }

    let weak_click = weak.clone();
    let id_click = id.clone();

    accessible_button(
        h_flex().id(format!("sidebar-project-{id}")),
        aria_label,
        true,
        palette,
        move |window, cx| {
            let _ = weak_click.update(cx, |this, cx| {
                this.select_nav(NavTarget::Project(id_click.clone()), window, cx);
            });
        },
    )
    .when_some(shortcut, |el, key| el.aria_keyshortcuts(key))
    .h(px(28.))
    .w_full()
    .px(px(8.))
    .gap(px(8.))
    .items_center()
    .rounded(px(6.))
    .when(has_problem, |el| el.opacity(0.6))
    .bg(if active {
        palette.surface_selected
    } else {
        palette.sidebar
    })
    .hover(|s| {
        s.bg(if active {
            palette.surface_selected
        } else {
            palette.surface_hover
        })
    })
    .child(project_prefix_pill(&id, prefix, palette))
    .child(
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_size(px(13.))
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
            .child(name),
    )
    .when(has_warning, |el| {
        el.child(
            div()
                .size(px(6.))
                .flex_shrink_0()
                .rounded_full()
                .bg(if is_error {
                    palette.danger
                } else {
                    palette.warning
                }),
        )
    })
    .when(proj.project.source.is_none(), |el| {
        el.child(backend_pill(proj.project.backend, palette, false))
    })
    .when_some(
        super::sync::project_waiting(model, proj, palette),
        |el, mark| el.child(mark),
    )
    .child(
        div()
            .flex_shrink_0()
            .min_w(px(14.))
            .text_right()
            .font_family(palette.mono_font)
            .text_size(px(11.))
            .text_color(palette.text_muted)
            .child(count.to_string()),
    )
    .into_any_element()
}

fn render_source_group(
    model: &AppModel,
    state: &SourceState,
    today: jiff::civil::Date,
    palette: &CadetPalette,
    shortcuts: &ShortcutRuntime,
    weak: &WeakEntity<CadetWindow>,
    cx: &App,
) -> AnyElement {
    let name = state.source.name.clone();
    let rows: Vec<AnyElement> = model
        .projects()
        .enumerate()
        .filter(|(_, project)| project.project.source.as_ref() == Some(&name))
        .map(|(index, project)| render_project(model, index, project, palette, shortcuts, weak, cx))
        .collect();
    let status = state.problem.as_ref().map(|problem| {
        let color = if matches!(
            problem.kind,
            ProblemKind::Unreachable | ProblemKind::RateLimited
        ) {
            palette.warning
        } else {
            palette.danger
        };
        let weak = weak.clone();
        let name = name.clone();
        let aria_label = format!("Open settings for source {name}: {}", problem.label());
        accessible_button(
            h_flex().id(format!("sidebar-source-status-{name}")),
            aria_label,
            true,
            palette,
            move |_, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.open_source_settings(Some(name.clone()), cx);
                });
            },
        )
        .flex_shrink_0()
        .gap(px(3.))
        .px(px(4.))
        .items_center()
        .rounded(px(4.))
        .hover(|s| s.bg(palette.surface_hover))
        .child(svg_icon("icons/triangle-alert.svg", 10., color))
        .child(
            div()
                .text_size(px(10.))
                .text_color(color)
                .child(problem.label()),
        )
    });
    let partial_badge = (status.is_none() && state.source.completeness.is_partial()).then(|| {
        accessible_label_node(format!("sidebar-source-partial-{name}"), "partial")
            .flex_shrink_0()
            .px(px(4.))
            .rounded(px(4.))
            .text_size(px(10.))
            .text_color(palette.warning)
    });
    let read_only_badge = (state.source.config.is_ok() && state.source.capabilities.is_read_only())
        .then(|| {
            accessible_label_node(format!("sidebar-source-readonly-{name}"), "read-only")
                .flex_shrink_0()
                .px(px(4.))
                .rounded(px(4.))
                .bg(palette.surface_elevated)
                .text_size(px(10.))
                .text_color(palette.text_muted)
        });
    let stale = state
        .problem
        .as_ref()
        .and(state.source.synced_ms)
        .map(|ms| {
            format!(
                "as of {}",
                format_synced(ms, today, &jiff::tz::TimeZone::system())
            )
        });
    let empty = rows.is_empty().then_some(match &state.problem {
        Some(_) => "Nothing read yet",
        None if state.source.synced_ms.is_none() => "Loading…",
        None => "No projects served",
    });
    let line = |id: String, text: String| {
        accessible_label_node(id, text)
            .px(px(8.))
            .text_size(px(10.))
            .text_color(palette.text_muted)
    };

    v_flex()
        .id(format!("sidebar-source-{name}"))
        .w_full()
        .flex_shrink_0()
        .pt(px(12.))
        .gap(px(2.))
        .child(
            h_flex()
                .w_full()
                .px(px(8.))
                .pb(px(2.))
                .gap(px(6.))
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap(px(5.))
                        .items_center()
                        .child(
                            div()
                                .id(format!("sidebar-source-heading-{name}"))
                                .role(Role::Heading)
                                .aria_level(3)
                                .aria_label(format!("Source {name}"))
                                .min_w_0()
                                .truncate()
                                .text_size(px(10.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_muted)
                                .child(name.to_uppercase()),
                        )
                        .when_some(read_only_badge, |el, badge| el.child(badge)),
                )
                .when_some(status, |el, status| el.child(status))
                .when_some(partial_badge, |el, badge| el.child(badge)),
        )
        .when_some(stale, |el, stale| {
            el.child(line(format!("sidebar-source-stale-{name}"), stale))
        })
        .when_some(empty, |el, text| {
            el.child(line(format!("sidebar-source-empty-{name}"), text.into()))
        })
        .children(rows)
        .into_any_element()
}

fn footer_button(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    hint: Option<&'static str>,
    shortcut: Option<String>,
    palette: &CadetPalette,
    on_click: impl Fn(&mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    accessible_button(h_flex().id(id), label, true, palette, on_click)
        .when_some(shortcut, |el, key| el.aria_keyshortcuts(key))
        .h(px(26.))
        .w_full()
        .px(px(8.))
        .gap(px(8.))
        .items_center()
        .rounded(px(5.))
        .hover(|s| s.bg(palette.surface_hover))
        .child(svg_icon(icon_path, 13., palette.text_muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .text_color(palette.text_secondary)
                .child(label),
        )
        .when_some(hint, |el, key| el.child(kbd_hint(key, palette)))
        .into_any_element()
}
