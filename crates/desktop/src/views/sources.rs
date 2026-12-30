use std::collections::HashMap;
use std::rc::Rc;

use cadet_sources::StorageKind;
use cadet_sources::credentials::insecure_url_warning;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};

use crate::remote::{
    ProblemContext, ProblemKind, RemoteProblem, SaveClaim, Secret, SourceForm, format_synced,
};
use crate::service::today_local;
use crate::shortcuts::SettingsData;
use crate::state::SourceState;
use crate::views::glyphs::remote_storage_label;

const PLAIN_HTTP: &str = "This address uses plain HTTP, so anyone on the network in between can read the token. Use HTTPS if the server offers it.";

pub struct SourceEditor {
    editing: Option<String>,
    pub name: Entity<InputState>,
    pub url: Entity<InputState>,
    pub token: Entity<InputState>,
    pub token_env: Entity<InputState>,
    pub projects: Entity<InputState>,
    pub exclude: Entity<InputState>,
    from_variable: bool,
    opened_with: [SharedString; 6],
    saving: Option<(String, SaveClaim)>,
    pub error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

// Also when Preferences closes: nobody would see what became of the source.
impl Drop for SourceEditor {
    fn drop(&mut self) {
        if let Some((_, claim)) = &self.saving {
            claim.cancel();
        }
    }
}

impl SourceEditor {
    fn has_text(&self, cx: &App) -> bool {
        let inputs = [
            &self.name,
            &self.url,
            &self.token,
            &self.token_env,
            &self.projects,
            &self.exclude,
        ];
        self.saving.is_none() && inputs.map(|input| input.read(cx).value()) != self.opened_with
    }

    fn is_insecure(&self, cx: &App) -> bool {
        insecure_url_warning(self.url.read(cx).value().trim()).is_some()
    }

    fn read(&self, cx: &App) -> Result<SourceForm, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let name = self.editing.clone().unwrap_or_else(|| text(&self.name));
        let url = text(&self.url);
        if name.is_empty() {
            return Err("Give the source a name.".into());
        }
        if url.is_empty() {
            return Err("Enter the address of its server.".into());
        }
        let (token, token_env) = if self.from_variable {
            let var = text(&self.token_env);
            if var.is_empty() {
                return Err("Enter the name of the variable that holds the token.".into());
            }
            (None, Some(var))
        } else {
            let token = Some(text(&self.token)).filter(|token| !token.is_empty());
            if token.is_none() && self.editing.is_none() {
                return Err("Enter the token of its server.".into());
            }
            (token.map(Secret::new), None)
        };
        let split_patterns = |input: &Entity<InputState>| -> Vec<String> {
            text(input)
                .split([',', ' '])
                .filter(|id| !id.is_empty())
                .map(String::from)
                .collect()
        };
        let projects = split_patterns(&self.projects);
        let exclude = split_patterns(&self.exclude);
        Ok(SourceForm {
            name,
            url,
            token,
            token_env,
            projects: Some(projects).filter(|ids| !ids.is_empty()),
            exclude,
            replace: self.editing.is_some(),
        })
    }

    fn explain(&self, name: &str, problem: &RemoteProblem, cx: &App) -> String {
        match problem.kind {
            ProblemKind::TokenRejected => "The server rejected this token.".into(),
            ProblemKind::NoToken if self.from_variable => {
                let var = self.token_env.read(cx).value().trim().to_string();
                problem.what_to_do(ProblemContext {
                    name,
                    token_env: Some(&var),
                })
            }
            ProblemKind::NoToken => {
                "No token is stored for this address. Enter the token of its server.".into()
            }
            _ if problem.may_be_saved => {
                format!(
                    "This source change may not have been saved: {}",
                    problem.detail
                )
            }
            _ => problem.detail.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProjectInfo {
    pub name: String,
    pub storage: Option<StorageKind>,
    pub listed: bool,
}

pub struct SourceList {
    pub states: Vec<SourceState>,
    pub error: Option<String>,
    pub project_counts: HashMap<String, usize>,
    pub source_projects: HashMap<String, Vec<SourceProjectInfo>>,
}

pub type SaveSourceFn = Rc<dyn Fn(SourceForm, &mut App) -> Option<SaveClaim>>;
pub type RemoveSourceFn = Rc<dyn Fn(String, &mut App) -> bool>;
pub type RefreshSourceFn = Rc<dyn Fn(&str, &mut App)>;

impl PartialEq for SourceList {
    fn eq(&self, other: &Self) -> bool {
        self.error == other.error
            && self.project_counts == other.project_counts
            && self.source_projects == other.source_projects
            && self.states.len() == other.states.len()
            && self.states.iter().zip(&other.states).all(|(a, b)| {
                a.source == b.source
                    && a.asking == b.asking
                    && a.problem == b.problem
                    && a.warnings == b.warnings
            })
    }
}

impl SourceList {
    fn find(&self, name: &str) -> Option<&SourceState> {
        self.states.iter().find(|state| state.source.name == name)
    }
}

#[derive(Clone)]
pub struct SourceActions {
    pub save: SaveSourceFn,
    pub remove: RemoveSourceFn,
    pub refresh: RefreshSourceFn,
}

pub struct SourcesView {
    data: Entity<SettingsData>,
    actions: SourceActions,
    editor: Option<SourceEditor>,
    confirming: Option<String>,
    removing: Option<String>,
    error: Option<String>,
    add_focus: FocusHandle,
    keep_focus: FocusHandle,
    // Takes the focus once it is drawn, so the keyboard always continues from somewhere.
    focus_next: Option<FocusHandle>,
    _observed: Subscription,
}

impl SourcesView {
    pub fn new(data: Entity<SettingsData>, actions: SourceActions, cx: &mut Context<Self>) -> Self {
        let observed = cx.observe(&data, |_, _, cx| cx.notify());
        Self {
            data,
            actions,
            editor: None,
            confirming: None,
            removing: None,
            error: None,
            add_focus: cx.focus_handle(),
            keep_focus: cx.focus_handle(),
            focus_next: None,
            _observed: observed,
        }
    }

    pub fn editor(&self) -> Option<&SourceEditor> {
        self.editor.as_ref()
    }

    pub fn data(&self) -> &Entity<SettingsData> {
        &self.data
    }

    // Whether leaving would lose something the user typed.
    pub fn has_text(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.has_text(cx))
    }

    pub fn refusal(&self) -> Option<&str> {
        self.editor.as_ref()?.error.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn open_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_editor(None, window, cx);
    }

    pub fn open_source(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let state = self
            .data
            .read(cx)
            .sources
            .as_ref()
            .and_then(|list| list.find(name))
            .cloned();
        if let Some(state) = state.filter(|state| state.source.config.is_ok()) {
            self.open_editor(Some(&state), window, cx);
        }
    }

    fn open_editor(
        &mut self,
        state: Option<&SourceState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let config = state.and_then(|state| state.source.config.as_ref().ok());
        let editing = state.map(|state| state.source.name.clone());
        let mut input = |placeholder: &'static str, value: String, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
                    .masked(masked)
            })
        };
        let name = input("studio", editing.clone().unwrap_or_default(), false);
        let url = input(
            "https://studio.example:7485",
            config.map(|c| c.url.clone()).unwrap_or_default(),
            false,
        );
        let token = input(
            if editing.is_some() {
                "Leave empty to keep the stored token"
            } else {
                "The token of its cadet-server"
            },
            String::new(),
            true,
        );
        let variable = config.and_then(|c| c.token_env.clone());
        let from_variable = variable.is_some();
        let token_env = input("CADET_STUDIO_TOKEN", variable.unwrap_or_default(), false);
        let projects = input(
            "All that it serves",
            config
                .and_then(|c| c.projects.as_ref())
                .map(|ids| ids.join(", "))
                .unwrap_or_default(),
            false,
        );
        let exclude = input(
            "None",
            config.map(|c| c.exclude.join(", ")).unwrap_or_default(),
            false,
        );
        let subscriptions = [&name, &url, &token, &token_env, &projects, &exclude]
            .map(|input| {
                cx.subscribe_in(
                    input,
                    window,
                    |this, _, event: &InputEvent, _, cx| match event {
                        InputEvent::PressEnter { .. } => this.submit(false, cx),
                        InputEvent::Change => cx.notify(),
                        _ => {}
                    },
                )
            })
            .into();
        let opened_with = [&name, &url, &token, &token_env, &projects, &exclude]
            .map(|input| input.read(cx).value());
        let first = if editing.is_none() {
            &name
        } else if from_variable {
            &token_env
        } else {
            &token
        };
        first.update(cx, |input, cx| input.focus(window, cx));
        self.confirming = None;
        self.error = None;
        self.editor = Some(SourceEditor {
            editing,
            name,
            url,
            token,
            token_env,
            projects,
            exclude,
            from_variable,
            opened_with,
            saving: None,
            error: None,
            _subscriptions: subscriptions,
        });
        cx.notify();
    }

    // A source that is being saved at this moment closes the editor itself when it is.
    pub fn cancel_editor(&mut self, cx: &mut Context<Self>) {
        let saving = self.editor.as_ref().and_then(|e| e.saving.as_ref());
        if saving.is_none_or(|(_, claim)| claim.cancel()) {
            self.close_editor(cx);
        }
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        self.focus_list(cx);
    }

    pub fn focus_list(&mut self, cx: &mut Context<Self>) {
        self.focus_next = Some(self.add_focus.clone());
        cx.notify();
    }

    pub fn use_variable(&mut self, from_variable: bool, cx: &mut Context<Self>) {
        if let Some(editor) = self.editor.as_mut() {
            editor.from_variable = from_variable;
        }
        cx.notify();
    }

    // `accepts_http` is set by the button that says so, never by Enter in a field.
    pub fn submit(&mut self, accepts_http: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if editor.saving.is_some() {
            return;
        }
        let form = match editor.read(cx) {
            Ok(_) if editor.is_insecure(cx) && !accepts_http => {
                Err("Press “Send Token over HTTP” if you want to go on.".to_string())
            }
            Ok(form) => {
                let exists = !form.replace
                    && self
                        .data
                        .read(cx)
                        .sources
                        .as_ref()
                        .is_some_and(|list| list.find(&form.name).is_some());
                if exists {
                    Err(format!(
                        "A source named {} already exists. Edit that one, or choose another name.",
                        form.name
                    ))
                } else {
                    Ok(form)
                }
            }
            Err(err) => Err(err),
        };
        match form {
            Ok(form) => {
                editor.error = None;
                let name = form.name.clone();
                editor.saving = (self.actions.save)(form, cx).map(|claim| (name, claim));
            }
            Err(err) => editor.error = Some(err),
        }
        cx.notify();
    }

    pub fn remove(&mut self, name: &str, cx: &mut Context<Self>) {
        self.confirming = None;
        self.error = None;
        self.removing = (self.actions.remove)(name.to_string(), cx).then(|| name.to_string());
        self.focus_list(cx);
    }

    pub fn source_changed(
        &mut self,
        name: &str,
        result: Result<(), RemoteProblem>,
        cx: &mut Context<Self>,
    ) {
        if self.removing.as_deref() == Some(name) {
            self.removing = None;
            self.error = result.err().map(|problem| {
                let verb = if problem.may_be_saved {
                    "may not have been removed"
                } else {
                    "was not removed"
                };
                format!("{name} {verb}: {}", problem.detail)
            });
        } else if let Some(editor) = self.editor.as_mut().filter(|editor| {
            editor
                .saving
                .as_ref()
                .is_some_and(|(saving, _)| saving == name)
        }) {
            match result {
                Ok(()) => self.close_editor(cx),
                Err(problem) => {
                    editor.saving = None;
                    editor.error = Some(editor.explain(name, &problem, cx));
                }
            }
        }
        cx.notify();
    }

    fn render_row(
        &self,
        state: &SourceState,
        projects: usize,
        source_projects: &[SourceProjectInfo],
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let name = state.source.name.clone();
        let synced = match state.source.synced_ms {
            _ if state.asking => "asking…".to_string(),
            Some(ms) => {
                let zone = jiff::tz::TimeZone::system();
                format!("synced {}", format_synced(ms, today_local(), &zone))
            }
            None => "not read yet".to_string(),
        };
        let plural = if projects == 1 { "" } else { "s" };
        let address = match &state.source.config {
            Ok(config) => config.url.clone(),
            Err(_) => "see config.toml".into(),
        };
        let summary = match state.source.synced_ms {
            Some(_) => {
                let version = state.source.server_version.as_deref().unwrap_or("unknown");
                format!("{address} · version {version} · {projects} project{plural} · {synced}")
            }
            None => format!("{address} · {projects} project{plural} · {synced}"),
        };
        let hidden = (!state.source.hidden.is_empty()).then(|| {
            format!(
                "Not shown, because a local project has the same id: {}",
                state.source.hidden.join(", ")
            )
        });
        let is_ok = state.source.config.is_ok();
        let is_unreachable = state
            .problem
            .as_ref()
            .is_some_and(|problem| problem.kind == ProblemKind::Unreachable);
        let problem_color = if is_unreachable {
            theme.warning
        } else {
            theme.danger
        };
        let is_removing = self.removing.as_ref() == Some(&name);
        let is_confirming = self.confirming.as_ref() == Some(&name);
        let line = |text: String, color| div().text_xs().text_color(color).child(text);
        let button = |action: &str, label: &'static str| {
            Button::new(format!("source-{action}-{name}"))
                .small()
                .label(label)
        };

        let actions = if is_confirming {
            let to_remove = name.clone();
            h_flex()
                .gap_2()
                .items_center()
                .child(line(
                    "Remove it from this app? Its server keeps everything.".into(),
                    theme.muted_foreground,
                ))
                .child(
                    button("keep", "Keep")
                        .track_focus(&self.keep_focus)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = None;
                            this.focus_list(cx);
                        })),
                )
                .child(
                    button("confirm", "Remove")
                        .danger()
                        .on_click(cx.listener(move |this, _, _, cx| this.remove(&to_remove, cx))),
                )
        } else {
            let (to_refresh, to_edit, to_confirm) = (name.clone(), name.clone(), name.clone());
            h_flex()
                .gap_2()
                .when(is_ok, |el| {
                    el.child(
                        button("refresh", "Refresh")
                            .disabled(state.asking)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                (this.actions.refresh)(&to_refresh, cx);
                            })),
                    )
                    .child(button("edit", "Edit…").on_click(cx.listener(
                        move |this, _, window, cx| this.open_source(&to_edit, window, cx),
                    )))
                })
                .child(
                    button(
                        "remove",
                        if is_removing {
                            "Removing…"
                        } else {
                            "Remove…"
                        },
                    )
                    .disabled(is_removing)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.confirming = Some(to_confirm.clone());
                        this.focus_next = Some(this.keep_focus.clone());
                        cx.notify();
                    })),
                )
        };

        v_flex()
            .w_full()
            .p_3()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .child(line(summary, theme.muted_foreground)),
                    )
                    .child(actions),
            )
            .when(!source_projects.is_empty(), |el| {
                el.child(h_flex().w_full().flex_wrap().pt_1().gap_1p5().children(
                    source_projects.iter().map(|project| {
                        let storage = remote_storage_label(project.storage);
                        let label = if project.listed {
                            format!("{} · {storage}", project.name)
                        } else {
                            format!("{} · {storage} · not listed", project.name)
                        };
                        div()
                            .px_2()
                            .py(px(1.))
                            .rounded(px(4.))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(label)
                    }),
                ))
            })
            .when_some(state.advice(), |el, advice| {
                el.child(line(advice, problem_color))
            })
            .children(
                state
                    .warnings
                    .iter()
                    .map(|warning| line(warning.clone(), theme.warning)),
            )
            .when_some(hidden, |el, text| {
                el.child(line(text, theme.muted_foreground))
            })
            .into_any_element()
    }

    fn render_editor(&self, editor: &SourceEditor, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let is_insecure = editor.is_insecure(cx);
        let is_saving = editor.saving.is_some();
        let label = |text: &'static str| {
            div()
                .w(px(110.))
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let row = |text: &'static str, field: AnyElement| {
            h_flex()
                .w_full()
                .gap_3()
                .items_center()
                .child(label(text))
                .child(div().flex_1().min_w_0().child(field))
        };
        let field = |input: &Entity<InputState>| {
            Input::new(input)
                .small()
                .disabled(is_saving)
                .into_any_element()
        };
        let from_variable = editor.from_variable;
        let title = match &editor.editing {
            Some(name) => format!("Edit {name}"),
            None => "Add a Source".into(),
        };
        let submit = match (is_saving, is_insecure) {
            (true, _) => "Connecting…",
            (false, true) => "Send Token over HTTP",
            (false, false) => "Connect",
        };

        v_flex()
            .id("source-editor")
            .w_full()
            .p_4()
            .gap_3()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.cancel_editor(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .when(editor.editing.is_none(), |el| {
                el.child(row("Name", field(&editor.name)))
            })
            .child(row("Address", field(&editor.url)))
            .child(row(
                if from_variable {
                    "Token variable"
                } else {
                    "Token"
                },
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        Button::new("source-token-kind")
                            .small()
                            .label(if from_variable {
                                "Store a Token"
                            } else {
                                "Use a Variable"
                            })
                            .disabled(is_saving)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.use_variable(!from_variable, cx);
                            })),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(field(if editor.from_variable {
                                &editor.token_env
                            } else {
                                &editor.token
                            })),
                    )
                    .into_any_element(),
            ))
            .child(row("Only projects", field(&editor.projects)))
            .child(row("Exclude projects", field(&editor.exclude)))
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .child(div().w(px(110.)).flex_shrink_0())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(
                                "Use * as a wildcard (for example team-* or private-*). Exclusions win.",
                            ),
                    ),
            )
            .when(is_insecure, |el| {
                el.child(div().text_xs().text_color(theme.warning).child(PLAIN_HTTP))
            })
            .when_some(editor.error.clone(), |el, error| {
                el.child(div().text_xs().text_color(theme.danger).child(error))
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("source-cancel")
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_editor(cx))),
                    )
                    .child(
                        Button::new("source-submit")
                            .small()
                            .primary()
                            .label(submit)
                            .disabled(is_saving)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.submit(is_insecure, cx)),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for SourcesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(focus) = self.focus_next.take() {
            focus.focus(window, cx);
        }
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let Some(list) = &self.data.read(cx).sources else {
            return div()
                .text_xs()
                .text_color(muted)
                .child("Open the Cadet window to see its sources.")
                .into_any_element();
        };
        let error = self.error.clone().or_else(|| list.error.clone());
        let editor = self
            .editor
            .as_ref()
            .map(|editor| self.render_editor(editor, cx));
        let is_empty = list.states.is_empty() && editor.is_none();
        let rows: Vec<AnyElement> = list
            .states
            .iter()
            .map(|state| {
                let projects = list
                    .project_counts
                    .get(&state.source.name)
                    .copied()
                    .unwrap_or(0);
                let items = list
                    .source_projects
                    .get(&state.source.name)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                self.render_row(state, projects, items, cx)
            })
            .collect();

        v_flex()
            .id("sources-scroll")
            .size_full()
            .overflow_y_scroll()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().text_color(muted).child(
                        "Projects of other machines that run cadet-server, next to your own.",
                    ))
                    .when(editor.is_none(), |el| {
                        el.child(
                            Button::new("source-add")
                                .small()
                                .primary()
                                .track_focus(&self.add_focus)
                                .label("Add Source…")
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open_new(window, cx)),
                                ),
                        )
                    }),
            )
            .when_some(error, |el, error| {
                el.child(div().text_xs().text_color(danger).child(error))
            })
            .when_some(editor, |el, editor| el.child(editor))
            .when(is_empty, |el| {
                el.child(div().text_xs().text_color(muted).child("No sources yet."))
            })
            .children(rows)
            .into_any_element()
    }
}
