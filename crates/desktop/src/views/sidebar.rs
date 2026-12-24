use gpui::{
    AnyElement, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, v_flex};

use crate::prefs::ThemeMode;
use crate::remote::{ProblemKind, format_synced};
use crate::service::{ProjectSnapshot, project_short_name};
use crate::state::{AppModel, NavTarget, SmartView, SourceState};
use crate::theme::CadetPalette;
use crate::views::glyphs::{backend_pill, kbd_hint, project_prefix_pill, svg_icon};
use crate::window::CadetWindow;

pub fn render_sidebar(
    model: &AppModel,
    palette: &CadetPalette,
    theme_mode: ThemeMode,
    width: f32,
    today: jiff::civil::Date,
    weak: WeakEntity<CadetWindow>,
) -> AnyElement {
    let smart_items = [
        (SmartView::Active, "icons/inbox.svg", "G A"),
        (SmartView::Eligible, "icons/circle-check.svg", "G E"),
        (SmartView::Overdue, "icons/clock.svg", "G O"),
        (SmartView::All, "icons/layers.svg", "G L"),
    ];

    let smart_section: Vec<_> = smart_items
        .into_iter()
        .map(|(view, icon_path, hint)| {
            let active = model.nav == NavTarget::Smart(view);
            let count = model.smart_view_count(view);
            let is_overdue_alert = view == SmartView::Overdue && count > 0;
            let weak_click = weak.clone();
            h_flex()
                .id(format!("sidebar-smart-{}", view.key()))
                .h(px(28.))
                .w_full()
                .px(px(8.))
                .gap(px(8.))
                .items_center()
                .rounded(px(6.))
                .cursor_pointer()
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
                .on_click(move |_, window, cx| {
                    let _ = weak_click.update(cx, |this, cx| {
                        this.select_nav(NavTarget::Smart(view), window, cx);
                    });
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
        .snapshot
        .projects
        .iter()
        .filter(|project| project.project.source.is_none())
        .map(|project| render_project(model, project, palette, &weak))
        .collect();
    let has_sources = !model.sources.is_empty();
    let source_groups: Vec<AnyElement> = model
        .sources
        .iter()
        .map(|state| render_source_group(model, state, today, palette, &weak))
        .collect();

    let (theme_icon, theme_label) = match theme_mode {
        ThemeMode::System => ("icons/monitor.svg", "Theme: System"),
        ThemeMode::Dark => ("icons/moon.svg", "Theme: Dark"),
        ThemeMode::Light => ("icons/sun.svg", "Theme: Light"),
    };

    let weak_legend = weak.clone();
    let weak_prefs = weak.clone();
    let weak_theme = weak;

    v_flex()
        .id("cadet-sidebar")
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
                                    div()
                                        .px(px(8.))
                                        .py(px(6.))
                                        .text_size(px(12.))
                                        .text_color(palette.text_muted)
                                        .child("No projects registered"),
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
    proj: &ProjectSnapshot,
    palette: &CadetPalette,
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let id = proj.project.id.clone();
    let active = model.nav == NavTarget::Project(id.clone());
    let name = project_short_name(&proj.project, proj.config.as_ref());
    let prefix = proj
        .config
        .as_ref()
        .map(|c| c.prefix.as_str())
        .unwrap_or(id.as_str());
    let count = model.project_active_count(&id);
    let source_problem = proj
        .project
        .source
        .as_deref()
        .and_then(|name| model.source_state(name))
        .is_some_and(|state| state.problem.is_some());
    let has_problem = model.remote_problem(&id).is_some();
    let is_error = proj.error.is_some() && !has_problem;
    let has_warning = is_error
        || has_problem && !source_problem
        || !proj.warnings.is_empty()
        || proj.pending_adoption > 0;
    let weak_click = weak.clone();
    let id_click = id.clone();

    h_flex()
        .id(format!("sidebar-project-{id}"))
        .h(px(28.))
        .w_full()
        .px(px(8.))
        .gap(px(8.))
        .items_center()
        .rounded(px(6.))
        .cursor_pointer()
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
        .on_click(move |_, window, cx| {
            let _ = weak_click.update(cx, |this, cx| {
                this.select_nav(NavTarget::Project(id_click.clone()), window, cx);
            });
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
    weak: &WeakEntity<CadetWindow>,
) -> AnyElement {
    let name = state.source.name.clone();
    let rows: Vec<AnyElement> = model
        .snapshot
        .projects
        .iter()
        .filter(|project| project.project.source.as_ref() == Some(&name))
        .map(|project| render_project(model, project, palette, weak))
        .collect();
    let status = state.problem.as_ref().map(|problem| {
        let color = if problem.kind == ProblemKind::Unreachable {
            palette.warning
        } else {
            palette.danger
        };
        let weak = weak.clone();
        let name = name.clone();
        h_flex()
            .id(format!("sidebar-source-status-{name}"))
            .flex_shrink_0()
            .gap(px(3.))
            .px(px(4.))
            .items_center()
            .rounded(px(4.))
            .cursor_pointer()
            .hover(|s| s.bg(palette.surface_hover))
            .on_click(move |_, _, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.open_source_settings(Some(name.clone()), cx);
                });
            })
            .child(svg_icon("icons/triangle-alert.svg", 10., color))
            .child(
                div()
                    .text_size(px(10.))
                    .text_color(color)
                    .child(problem.label()),
            )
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
    let line = |text: String| {
        div()
            .px(px(8.))
            .text_size(px(10.))
            .text_color(palette.text_muted)
            .child(text)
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
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(10.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_muted)
                        .child(name.to_uppercase()),
                )
                .when_some(status, |el, status| el.child(status)),
        )
        .when_some(stale, |el, stale| el.child(line(stale)))
        .when_some(empty, |el, text| el.child(line(text.into())))
        .children(rows)
        .into_any_element()
}

fn footer_button(
    id: &'static str,
    icon_path: &'static str,
    label: &'static str,
    hint: Option<&'static str>,
    palette: &CadetPalette,
    on_click: impl Fn(&mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    h_flex()
        .id(id)
        .h(px(26.))
        .w_full()
        .px(px(8.))
        .gap(px(8.))
        .items_center()
        .rounded(px(5.))
        .cursor_pointer()
        .hover(|s| s.bg(palette.surface_hover))
        .on_click(move |_, window, cx| on_click(window, cx))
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
