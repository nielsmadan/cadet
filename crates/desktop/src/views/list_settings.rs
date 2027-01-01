use std::collections::BTreeSet;
use std::rc::Rc;

use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use crate::list_items::{FieldChoice, ListChange, ListItems, ListPart};
use crate::shortcuts::SettingsData;
use crate::views::a11y::{accessible_heading, accessible_label_node, live_alert};

pub type ListChangeHandler = Rc<dyn Fn(ListChange, &mut App)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListSettings {
    pub items: ListItems,
    pub choices: Vec<FieldChoice>,
    pub notice: Option<String>,
}

pub struct ListSettingsView {
    data: Entity<SettingsData>,
    change: ListChangeHandler,
    // Stays on offer until the window closes, so unchecking one can be taken back.
    undeclared: BTreeSet<String>,
    _observed: Subscription,
}

fn undeclared(data: &SettingsData) -> impl Iterator<Item = String> + '_ {
    data.list
        .iter()
        .flat_map(|list| &list.choices)
        .filter(|choice| choice.projects.is_empty())
        .map(|choice| choice.name.clone())
}

fn projects_text(projects: &[String]) -> String {
    match projects {
        [] => "Not in any loaded project".into(),
        [one, two, three, rest @ ..] if !rest.is_empty() => {
            format!("{one}, {two}, {three} and {} more", rest.len())
        }
        few => few.join(", "),
    }
}

impl ListSettingsView {
    pub fn new(
        data: Entity<SettingsData>,
        change: ListChangeHandler,
        cx: &mut Context<Self>,
    ) -> Self {
        let observed = cx.observe(&data, |this, data, cx| {
            this.undeclared.extend(undeclared(data.read(cx)));
            cx.notify();
        });
        let undeclared = undeclared(data.read(cx)).collect();
        Self {
            data,
            change,
            undeclared,
            _observed: observed,
        }
    }

    fn checkbox(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        checked: bool,
        change: impl Fn(bool) -> ListChange + 'static,
    ) -> Checkbox {
        let handler = Rc::clone(&self.change);
        Checkbox::new(id.into())
            .small()
            .label(label.into())
            .checked(checked)
            .on_change(move |shown, _, cx| handler(change(*shown), cx))
    }
}

impl Render for ListSettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let warning = cx.theme().warning;
        let Some(settings) = &self.data.read(cx).list else {
            return accessible_label_node(
                "list-settings-unavailable",
                "Open the Cadet window to choose what its lists show.",
            )
            .text_xs()
            .text_color(muted)
            .into_any_element();
        };
        let items = &settings.items;
        let reset = Rc::clone(&self.change);

        let parts = ListPart::ALL.map(|part| {
            self.checkbox(
                format!("list-part-{}", part.as_str()),
                part.label(),
                items.shows(part),
                move |shown| ListChange::Part { part, shown },
            )
        });
        let mut choices = settings.choices.clone();
        for name in &self.undeclared {
            if let Err(place) = choices.binary_search_by(|choice| choice.name.cmp(name)) {
                choices.insert(
                    place,
                    FieldChoice {
                        name: name.clone(),
                        label: name.clone(),
                        projects: Vec::new(),
                    },
                );
            }
        }
        let qualified = crate::views::disambiguated_display_names(
            choices
                .iter()
                .map(|choice| (choice.name.as_str(), choice.label.as_str())),
        );
        for choice in &mut choices {
            if let Some(label) = qualified.get(&choice.name) {
                choice.label = label.clone();
            }
        }
        let has_choices = !choices.is_empty();
        let fields = choices.into_iter().map(|choice| {
            let projects = projects_text(&choice.projects);
            let name = choice.name.clone();
            let selector = format!("list-choice-{name}");
            let label = choice.label.clone();
            h_flex()
                .debug_selector(move || selector)
                .w_full()
                .gap_3()
                .items_center()
                .child(
                    self.checkbox(
                        format!("list-field-{name}"),
                        label.clone(),
                        items.shows_field(&name),
                        move |shown| ListChange::Field {
                            name: name.clone(),
                            shown,
                        },
                    )
                    .accessibility_label(format!("{}, {projects}", label)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(muted)
                        .child(projects),
                )
        });

        v_flex()
            .id("list-settings-scroll")
            .role(Role::Region)
            .aria_label("List")
            .size_full()
            .gap_4()
            .when_some(settings.notice.clone(), |el, notice| {
                el.child(
                    live_alert("list-settings-notice", notice)
                        .text_xs()
                        .text_color(warning),
                )
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        accessible_label_node(
                            "list-settings-intro",
                            "What each task shows in the task list on this computer. State and title always stay.",
                        )
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted),
                    )
                    .child(
                        Button::new("list-settings-reset")
                            .small()
                            .label("Restore Defaults")
                            .disabled(*items == ListItems::default())
                            .on_click(move |_, _, cx| reset(ListChange::Reset, cx)),
                    ),
            )
            .child(
                v_flex()
                    .id("list-settings-parts")
                    .role(Role::Group)
                    .aria_label("Task details")
                    .gap_2()
                    .child(
                        accessible_heading("list-settings-parts-heading", 2, "Task details")
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .children(parts),
            )
            .child(
                v_flex()
                    .id("list-settings-fields")
                    .role(Role::Group)
                    .aria_label("Custom fields")
                    .gap_2()
                    .pb(px(8.))
                    .child(
                        accessible_heading("list-settings-fields-heading", 2, "Custom fields")
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM),
                    )
                    .when(!has_choices, |el| {
                        el.child(
                            accessible_label_node(
                                "list-settings-no-fields",
                                "No loaded project declares a custom field.",
                            )
                            .text_xs()
                            .text_color(muted),
                        )
                    })
                    .children(fields),
            )
            .overflow_y_scrollbar()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_beyond_the_third_are_counted() {
        let names = ["A", "B", "C", "D", "E"].map(String::from);
        assert_eq!(projects_text(&names), "A, B, C and 2 more");
        assert_eq!(projects_text(&names[..3]), "A, B, C");
    }
}
