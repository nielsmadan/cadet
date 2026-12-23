use gpui::{
    AnyElement, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{h_flex, v_flex};

use crate::prefs::ThemeMode;
use crate::service::project_display_name;
use crate::state::{AppModel, NavTarget, SmartView};
use crate::theme::CadetPalette;
use crate::views::glyphs::{backend_pill, kbd_hint, project_prefix_pill, svg_icon};
use crate::window::CadetWindow;

pub fn render_sidebar(
    model: &AppModel,
    palette: &CadetPalette,
    theme_mode: ThemeMode,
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

    let project_rows: Vec<AnyElement> = model
        .snapshot
        .projects
        .iter()
        .map(|proj| {
            let id = proj.project.id.clone();
            let active = model.nav == NavTarget::Project(id.clone());
            let name = project_display_name(&proj.project, proj.config.as_ref());
            let prefix = proj
                .config
                .as_ref()
                .map(|c| c.prefix.as_str())
                .unwrap_or(id.as_str());
            let count = model.project_active_count(&id);
            let has_warning =
                proj.error.is_some() || !proj.warnings.is_empty() || proj.pending_adoption > 0;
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
                    el.child(div().size(px(6.)).flex_shrink_0().rounded_full().bg(
                        if proj.error.is_some() {
                            palette.danger
                        } else {
                            palette.warning
                        },
                    ))
                })
                .child(backend_pill(proj.project.backend, palette, false))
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
        })
        .collect();

    let (theme_icon, theme_label) = match theme_mode {
        ThemeMode::System => ("icons/monitor.svg", "Theme: System"),
        ThemeMode::Dark => ("icons/moon.svg", "Theme: Dark"),
        ThemeMode::Light => ("icons/sun.svg", "Theme: Light"),
    };

    let weak_collapse = weak.clone();
    let weak_legend = weak.clone();
    let weak_prefs = weak.clone();
    let weak_theme = weak;

    v_flex()
        .id("cadet-sidebar")
        .w(px(224.))
        .flex_shrink_0()
        .h_full()
        .bg(palette.sidebar)
        .border_r_1()
        .border_color(palette.border_subtle)
        .child(
            h_flex()
                .h(px(38.))
                .w_full()
                .flex_shrink_0()
                .pl(px(if cfg!(target_os = "macos") { 74. } else { 12. }))
                .pr(px(8.))
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(13.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_primary)
                        .child("Cadet"),
                )
                .child(
                    div()
                        .id("sidebar-collapse-btn")
                        .size(px(24.))
                        .rounded(px(5.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.surface_hover))
                        .on_click(move |_, _, cx| {
                            let _ = weak_collapse.update(cx, |this, cx| {
                                this.toggle_sidebar(cx);
                            });
                        })
                        .child(svg_icon(
                            "icons/panel-left-close.svg",
                            14.,
                            palette.text_muted,
                        )),
                ),
        )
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
                                && project_rows.is_empty(),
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
                        .children(project_rows),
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
