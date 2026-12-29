use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use cadet_core::Priority;
use cadet_desktop::DesktopConfig;
use cadet_desktop::prefs::{DEFAULT_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH};
use cadet_desktop::remote::{ProblemKind, RemoteNotice, RemoteProblem};
use cadet_desktop::service::{CadetService, CreateDraft};
use cadet_desktop::state::{NavTarget, Route, SmartView};
use cadet_desktop::theme::CadetPalette;
use cadet_desktop::views::a11y::{accessible_button_with_focus, tab_traversable_textarea};
use cadet_desktop::views::list::render_remote_notice;
use cadet_desktop::window::CadetWindow;
use gpui::{
    AppContext as _, Context, Entity, FocusHandle, Focusable as _, InteractiveElement as _,
    IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, ParentElement as _, Render,
    Styled as _, TestAppContext, VisualTestContext, Window, div, px,
};
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::{Root, WindowExt as _};
use serde_json::Value;

fn today() -> jiff::civil::Date {
    jiff::civil::date(2026, 8, 10)
}

fn seed_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let proj_dir = root.join("alpha");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join("project.toml"),
        r#"[project]
id = "alpha"
name = "Alpha Synthetic"
prefix = "ALP"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]
"#,
    )
    .unwrap();
    let mut reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(cadet_registry::Project {
        id: "alpha".into(),
        path: Some(proj_dir.clone()),
        place: None,
        backend: cadet_registry::BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.set_default("alpha").unwrap();
    reg.save().unwrap();

    let svc = CadetService::new(home.clone());
    svc.create_task(
        "alpha",
        CreateDraft {
            title: "First synthetic task".into(),
            priority: Some(Priority::from("high")),
            tags: vec!["a11y".into()],
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    svc.create_task(
        "alpha",
        CreateDraft {
            title: "Second synthetic task".into(),
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    (dir, home)
}

fn open_window(home: PathBuf, cx: &mut TestAppContext) -> (Entity<CadetWindow>, VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let config = DesktopConfig {
        cadet_home: home,
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let mut slot = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new(config, window, cx);
            win.set_today_override(Some(today()));
            win
        });
        slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = slot.unwrap();
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.simulate_accessibility_activation();
    wait_for(&mut vcx, &view, |w| {
        w.model().workspace_loaded && w.active_requests() == 0
    });
    draw(&mut vcx);
    (view, vcx)
}

fn wait_for(
    vcx: &mut VisualTestContext,
    view: &Entity<CadetWindow>,
    cond: impl Fn(&CadetWindow) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !view.read_with(vcx, |w, _| cond(w)) {
        assert!(Instant::now() < deadline, "timed out waiting for condition");
        vcx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn draw(vcx: &mut VisualTestContext) {
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
}

fn press_key(vcx: &mut VisualTestContext, key: &'static str) {
    let keystroke = Keystroke::parse(key).unwrap();
    vcx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    vcx.simulate_event(KeyUpEvent { keystroke });
    draw(vcx);
}

fn a11y_tree(vcx: &mut VisualTestContext) -> Value {
    draw(vcx);
    let raw = vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .expect("accessibility tree should be active");
    serde_json::from_str(&raw).expect("valid a11y tree json")
}

fn focused_node(tree: &Value) -> Option<&Value> {
    let key = tree.get("gpui_focus")?.as_str()?;
    tree.get("nodes")?.get(key)
}

fn active_descendant_node(tree: &Value) -> Option<&Value> {
    let key = tree.get("active_descendant_focus")?.as_str()?;
    tree.get("nodes")?.get(key)
}

fn element_name(node: &Value) -> Option<&str> {
    let raw = node.get("element_id")?.as_str()?;
    Some(
        raw.strip_prefix("Name(\"")
            .and_then(|rest| rest.strip_suffix("\")"))
            .unwrap_or(raw),
    )
}

fn find_node_by_element_id<'a>(tree: &'a Value, id: &str) -> Option<&'a Value> {
    tree.get("nodes")?
        .as_object()?
        .values()
        .find(|node| element_name(node) == Some(id))
}

fn tab_until(vcx: &mut VisualTestContext, target_id: &str, backwards: bool) -> Value {
    let key = if backwards { "shift-tab" } else { "tab" };
    let mut visited = Vec::new();
    for _ in 0..80 {
        press_key(vcx, key);
        let tree = a11y_tree(vcx);
        if let Some(node) = focused_node(&tree) {
            let id = element_name(node).unwrap_or("<unnamed>").to_string();
            if id == target_id {
                return node.clone();
            }
            visited.push(id);
        }
    }
    panic!("did not reach {target_id} via {key}; visited: {visited:?}");
}

#[gpui::test]
fn window_shell_tab_traversal_single_activation_and_a11y_semantics(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let initial = a11y_tree(&mut vcx);
    let root_node = focused_node(&initial).expect("root focus has an a11y node");
    assert_eq!(element_name(root_node), Some("cadet-window-root"));
    assert_eq!(root_node["aria"]["role"], "Main");
    assert_eq!(root_node["aria"]["label"], "Cadet workspace");

    let expected_sidebar_shortcut = view
        .read_with(&vcx, |w, cx| {
            w.shortcuts().primary_shortcut_label(
                cadet_desktop::shortcuts::CTX_APP,
                "toggle_sidebar",
                cx,
            )
        })
        .expect("toggle_sidebar has default shortcut");
    let expected_palette_shortcut = view
        .read_with(&vcx, |w, cx| {
            w.shortcuts().primary_shortcut_label(
                cadet_desktop::shortcuts::CTX_APP,
                "command_palette",
                cx,
            )
        })
        .expect("command_palette has default shortcut");

    let toggle = tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    assert_eq!(toggle["aria"]["role"], "Button");
    assert_eq!(toggle["aria"]["label"], "Hide sidebar");
    assert_eq!(toggle["aria"]["expanded"], true);
    assert_eq!(
        toggle["aria"]["keyboard_shortcut"],
        expected_sidebar_shortcut
    );

    press_key(&mut vcx, "enter");
    assert!(
        view.read_with(&vcx, |w, _| w.model().sidebar_collapsed),
        "Enter on sidebar toggle must collapse sidebar exactly once"
    );
    let tree_collapsed = a11y_tree(&mut vcx);
    let toggle_collapsed =
        find_node_by_element_id(&tree_collapsed, "titlebar-sidebar-toggle-btn").unwrap();
    assert_eq!(toggle_collapsed["aria"]["label"], "Show sidebar");
    assert_eq!(toggle_collapsed["aria"]["expanded"], false);

    press_key(&mut vcx, "space");
    assert!(
        !view.read_with(&vcx, |w, _| w.model().sidebar_collapsed),
        "Space on sidebar toggle must expand sidebar back exactly once"
    );

    let palette_btn = tab_until(&mut vcx, "titlebar-palette-btn", false);
    assert_eq!(palette_btn["aria"]["role"], "Button");
    assert_eq!(palette_btn["aria"]["label"], "Command palette");
    assert_eq!(
        palette_btn["aria"]["keyboard_shortcut"],
        expected_palette_shortcut
    );

    let splitter = tab_until(&mut vcx, "sidebar-resize-handle", false);
    assert_eq!(splitter["aria"]["role"], "Splitter");
    assert_eq!(splitter["aria"]["label"], "Resize sidebar");
    assert_eq!(splitter["aria"]["orientation"], "Vertical");
    assert_eq!(
        splitter["aria"]["numeric_value"],
        f64::from(DEFAULT_SIDEBAR_WIDTH)
    );
    assert_eq!(
        splitter["aria"]["min_numeric_value"],
        f64::from(MIN_SIDEBAR_WIDTH)
    );
    let expected_max = vcx.update(|window, _| {
        let viewport_w = f32::from(window.viewport_size().width);
        let bound = if viewport_w > 0.0 {
            (viewport_w - 360.0).clamp(f32::from(MIN_SIDEBAR_WIDTH), f32::from(MAX_SIDEBAR_WIDTH))
        } else {
            f32::from(MAX_SIDEBAR_WIDTH)
        };
        f64::from(bound.max(f32::from(DEFAULT_SIDEBAR_WIDTH)))
    });
    assert_eq!(splitter["aria"]["max_numeric_value"], expected_max);

    let back_to_palette = tab_until(&mut vcx, "titlebar-palette-btn", true);
    assert_eq!(element_name(&back_to_palette), Some("titlebar-palette-btn"));

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| w.show_notice("Saved changes", false, cx));
    });
    let with_toast = a11y_tree(&mut vcx);
    let toast_msg = find_node_by_element_id(&with_toast, "toast-message").unwrap();
    assert_eq!(toast_msg["aria"]["role"], "Status");
    assert_eq!(toast_msg["aria"]["label"], "Saved changes");
    assert_eq!(toast_msg["aria"]["value"], "Saved changes");

    let dismiss = tab_until(&mut vcx, "toast-dismiss-btn", false);
    assert_eq!(dismiss["aria"]["role"], "Button");
    assert_eq!(dismiss["aria"]["label"], "Dismiss notification");

    press_key(&mut vcx, "space");
    let after_dismiss = a11y_tree(&mut vcx);
    assert!(
        find_node_by_element_id(&after_dismiss, "toast-message").is_none(),
        "Space on toast dismiss must remove toast"
    );
    assert_eq!(
        focused_node(&after_dismiss).and_then(element_name),
        Some("cadet-window-root"),
        "Dismissing focused toast must return focus to cadet-window-root"
    );
    let after_toast_tab = tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    assert_eq!(
        element_name(&after_toast_tab),
        Some("titlebar-sidebar-toggle-btn")
    );

    tab_until(&mut vcx, "sidebar-resize-handle", false);
    press_key(&mut vcx, "cmd-\\");
    assert!(
        view.read_with(&vcx, |w, _| w.model().sidebar_collapsed),
        "Cmd+\\ while splitter is focused must collapse sidebar"
    );
    let after_collapse = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_collapse).and_then(element_name),
        Some("cadet-window-root"),
        "Unmounting focused splitter must recover focus to cadet-window-root"
    );
    let after_collapse_tab = tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    assert_eq!(
        element_name(&after_collapse_tab),
        Some("titlebar-sidebar-toggle-btn")
    );
    press_key(&mut vcx, "cmd-\\");
    assert!(!view.read_with(&vcx, |w, _| w.model().sidebar_collapsed));
}

#[gpui::test]
fn sidebar_splitter_keyboard_and_a11y_controls(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    tab_until(&mut vcx, "sidebar-resize-handle", false);
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH
    );

    press_key(&mut vcx, "right");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH + 16
    );
    let tree = a11y_tree(&mut vcx);
    let splitter = find_node_by_element_id(&tree, "sidebar-resize-handle").unwrap();
    assert_eq!(
        splitter["aria"]["numeric_value"],
        f64::from(DEFAULT_SIDEBAR_WIDTH + 16)
    );
    let actions = splitter["aria"]["on_action"].as_array().unwrap();
    assert!(actions.iter().any(|a| a == "Increment"));
    assert!(actions.iter().any(|a| a == "Decrement"));
    assert!(actions.iter().any(|a| a == "SetValue"));

    press_key(&mut vcx, "left");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH
    );

    press_key(&mut vcx, "home");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        MIN_SIDEBAR_WIDTH
    );

    press_key(&mut vcx, "end");
    let widened = view.read_with(&vcx, |w, _| w.sidebar_width());
    assert!(widened > MIN_SIDEBAR_WIDTH && widened <= MAX_SIDEBAR_WIDTH);

    press_key(&mut vcx, "0");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH
    );

    press_key(&mut vcx, "right");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH + 16
    );
    press_key(&mut vcx, "enter");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.sidebar_width()),
        DEFAULT_SIDEBAR_WIDTH
    );
}

#[gpui::test]
fn cadet_control_gates_list_shortcuts_keeps_cmd_z_and_escape_returns_to_list(
    cx: &mut TestAppContext,
) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.select_nav(NavTarget::Project("alpha".into()), window, cx);
        });
    });
    draw(&mut vcx);

    let first_selected = view.read_with(&vcx, |w, _| w.model().selected_task().cloned());
    assert!(first_selected.is_some());

    tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);

    press_key(&mut vcx, "down");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().selected_task().cloned()),
        first_selected,
        "Down arrow on focused CadetControl must not move list selection"
    );

    press_key(&mut vcx, "enter");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::List,
        "Enter on focused button must not trigger ListAction::OpenDetail"
    );
    assert!(view.read_with(&vcx, |w, _| w.model().sidebar_collapsed));

    press_key(&mut vcx, "space");
    assert!(!view.read_with(&vcx, |w, _| w.model().sidebar_collapsed));

    let target_uid = first_selected.as_ref().unwrap().uid.clone();
    let task_state = |w: &CadetWindow, uid: &str| {
        w.model()
            .project_snapshot("alpha")
            .and_then(|p| p.tasks.iter().find(|t| t.summary.uid == uid))
            .map(|t| t.summary.state.clone())
    };
    assert_eq!(
        view.read_with(&vcx, |w, _| task_state(w, &target_uid))
            .as_deref(),
        Some("todo")
    );

    vcx.update(|_, cx| {
        let task = view.read(cx).model().selected_task().cloned().unwrap();
        view.update(cx, |w, cx| w.request_complete_task(task, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && task_state(w, &target_uid).as_deref() == Some("done")
    });

    tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    press_key(&mut vcx, "cmd-z");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && task_state(w, &target_uid).as_deref() == Some("todo")
    });

    vcx.update(|_, cx| {
        let task = first_selected.clone().unwrap();
        view.update(cx, |w, cx| w.request_complete_task(task, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && task_state(w, &target_uid).as_deref() == Some("done")
    });
    vcx.update(|window, cx| {
        let input = view.read(cx).search_input().clone();
        input.update(cx, |state, cx| state.focus(window, cx));
    });
    vcx.simulate_input("abc");
    draw(&mut vcx);
    assert_eq!(
        view.read_with(&vcx, |w, cx| w.search_input().read(cx).value().to_string()),
        "abc"
    );
    press_key(&mut vcx, "cmd-z");
    assert_eq!(
        view.read_with(&vcx, |w, _| task_state(w, &target_uid))
            .as_deref(),
        Some("done"),
        "Cmd+Z inside search_input must not trigger project undo"
    );

    tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    press_key(&mut vcx, "escape");
    let tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&tree).and_then(element_name),
        Some("cadet-window-root")
    );
}

#[gpui::test]
fn modal_cancellation_restores_focus_to_trigger_control_and_nested_input(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    tab_until(&mut vcx, "titlebar-palette-btn", false);
    press_key(&mut vcx, "enter");
    assert!(
        vcx.update(|window, cx| window.has_active_dialog(cx)),
        "Enter on Command Palette trigger should open palette dialog"
    );
    press_key(&mut vcx, "escape");
    let restored = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&restored).and_then(element_name),
        Some("titlebar-palette-btn"),
        "Cancelling modal must restore focus to the trigger control"
    );

    vcx.update(|window, cx| {
        let input = view.read(cx).search_input().clone();
        input.update(cx, |state, cx| state.focus(window, cx));
    });
    draw(&mut vcx);
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.open_quick_create(window, cx));
    });
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "escape");
    let search_focused = vcx.update(|window, cx| {
        view.read(cx)
            .search_input()
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
    });
    assert!(
        search_focused,
        "Cancelling modal opened from nested input must restore focus to that input"
    );

    tab_until(&mut vcx, "titlebar-palette-btn", false);
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    vcx.simulate_input("Go to Overdue");
    draw(&mut vcx);
    press_key(&mut vcx, "enter");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().nav.clone()),
        NavTarget::Smart(SmartView::Overdue)
    );
    let after_nav = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_nav).and_then(element_name),
        Some("cadet-window-root"),
        "Command Palette navigation from trigger button must leave focus on cadet-window-root"
    );
}

#[gpui::test]
fn detail_escape_from_cadet_control_returns_to_root_clean_and_dirty(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let target = view
        .read_with(&vcx, |w, _| w.model().selected_task().cloned())
        .expect("selected task");
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    press_key(&mut vcx, "escape");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::Detail(target.clone()),
        "First Escape from focused CadetControl in Detail must stay on Detail"
    );
    let after_first = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_first).and_then(element_name),
        Some("cadet-window-root")
    );

    press_key(&mut vcx, "escape");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::List,
        "Second Escape from cadet-window-root in clean Detail must return to List"
    );

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });
    vcx.update(|window, cx| {
        let title = view.read(cx).detail_editor().unwrap().title_input.clone();
        title.update(cx, |input, cx| input.focus(window, cx));
    });
    vcx.simulate_input(" dirty");
    draw(&mut vcx);
    assert!(view.read_with(&vcx, |w, _| w.detail_has_unsaved_edits()));

    tab_until(&mut vcx, "titlebar-sidebar-toggle-btn", false);
    press_key(&mut vcx, "escape");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::Detail(target),
        "Escape from CadetControl in dirty Detail must stay on Detail"
    );
    let after_dirty_esc = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_dirty_esc).and_then(element_name),
        Some("cadet-window-root")
    );
    assert!(
        view.read_with(&vcx, |w, _| w.model().transient_toast.is_none()),
        "Escape from CadetControl in dirty Detail must not trigger unsaved-edits refusal toast"
    );
}

struct TextareaTrapHarness {
    textarea: Entity<TextareaState>,
    before_focus: FocusHandle,
    after_focus: FocusHandle,
    outside_focus: FocusHandle,
}

impl Render for TextareaTrapHarness {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let outside = self.outside_focus.clone();
        div().id("harness-root").size_full().child(
            div()
                .id("outside-btn")
                .track_focus(&outside.tab_index(0).tab_stop(true))
                .child("Outside"),
        )
    }
}

#[gpui::test]
fn textarea_tab_and_shift_tab_escape_and_respect_modal_containment(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let palette = CadetPalette::light();
    let activations = Rc::new(Cell::new(0usize));
    let dialog_ok = Rc::new(Cell::new(0usize));
    let mut harness_slot = None;

    let window = cx.add_window(|window, cx| {
        let textarea = cx.new(|cx| TextareaState::new(window, cx));
        let before_focus = cx.focus_handle();
        let after_focus = cx.focus_handle();
        let outside_focus = cx.focus_handle();
        let view = cx.new(|_| TextareaTrapHarness {
            textarea,
            before_focus,
            after_focus,
            outside_focus,
        });
        harness_slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let harness = harness_slot.unwrap();
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.simulate_accessibility_activation();

    let (textarea, before_focus, after_focus, outside_focus) = harness.read_with(&vcx, |h, _| {
        (
            h.textarea.clone(),
            h.before_focus.clone(),
            h.after_focus.clone(),
            h.outside_focus.clone(),
        )
    });

    vcx.update(|window, cx| {
        let textarea = textarea.clone();
        let before_focus = before_focus.clone();
        let after_focus = after_focus.clone();
        let activations_btn = Rc::clone(&activations);
        let dialog_ok_cb = Rc::clone(&dialog_ok);
        window.open_dialog(cx, move |dialog, _, cx| {
            let textarea = textarea.clone();
            let before_focus = before_focus.clone();
            let after_focus = after_focus.clone();
            let activations_btn = Rc::clone(&activations_btn);
            let dialog_ok_cb = Rc::clone(&dialog_ok_cb);
            dialog
                .title("Test Modal")
                .close_button(false)
                .keyboard(true)
                .on_ok(move |_, _, _| {
                    dialog_ok_cb.set(dialog_ok_cb.get() + 1);
                    true
                })
                .child(
                    div()
                        .id("modal-body")
                        .p(px(8.))
                        .child(
                            accessible_button_with_focus(
                                div().id("before-btn"),
                                &before_focus,
                                "Before button",
                                true,
                                &palette,
                                {
                                    let activations_btn = Rc::clone(&activations_btn);
                                    move |_, _| {
                                        activations_btn.set(activations_btn.get() + 1);
                                    }
                                },
                            )
                            .child("Before"),
                        )
                        .child(tab_traversable_textarea(
                            "traversable-ta",
                            Textarea::new(&textarea).aria_label("Notes"),
                            cx,
                        ))
                        .child(
                            accessible_button_with_focus(
                                div().id("after-btn"),
                                &after_focus,
                                "After button",
                                true,
                                &palette,
                                move |_, _| {
                                    activations_btn.set(activations_btn.get() + 1);
                                },
                            )
                            .child("After"),
                        ),
                )
        });
    });
    draw(&mut vcx);

    vcx.update(|window, cx| {
        textarea.update(cx, |state, cx| state.focus(window, cx));
    });
    draw(&mut vcx);

    press_key(&mut vcx, "tab");
    assert!(
        vcx.update(|window, _| after_focus.is_focused(window)),
        "Tab must leave Textarea to the next control"
    );
    assert!(
        !vcx.update(|window, _| outside_focus.is_focused(window)),
        "Focus must remain contained inside the modal"
    );
    assert_eq!(
        textarea.read_with(&vcx, |state, _| state.value().to_string()),
        "",
        "Tab must not insert a tab character into Textarea"
    );

    press_key(&mut vcx, "enter");
    assert_eq!(activations.get(), 1);
    assert_eq!(dialog_ok.get(), 0, "claim_enter must stop dialog confirm");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    press_key(&mut vcx, "space");
    assert_eq!(activations.get(), 2);
    assert_eq!(dialog_ok.get(), 0);

    press_key(&mut vcx, "shift-tab");
    assert!(vcx.update(|window, cx| textarea.read(cx).focus_handle(cx).is_focused(window)));

    press_key(&mut vcx, "shift-tab");
    assert!(vcx.update(|window, _| before_focus.is_focused(window)));

    press_key(&mut vcx, "shift-tab");
    assert!(vcx.update(|window, _| after_focus.is_focused(window)));
    assert!(!vcx.update(|window, _| outside_focus.is_focused(window)));

    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

    vcx.update(|window, cx| {
        let textarea = textarea.clone();
        let after_focus = after_focus.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let textarea = textarea.clone();
            let after_focus = after_focus.clone();
            dialog
                .title("Boundary Modal")
                .close_button(false)
                .keyboard(true)
                .child(
                    div()
                        .id("boundary-modal-body")
                        .p(px(8.))
                        .child(tab_traversable_textarea(
                            "boundary-first-ta",
                            Textarea::new(&textarea).aria_label("First notes"),
                            cx,
                        ))
                        .child(
                            accessible_button_with_focus(
                                div().id("boundary-last-btn"),
                                &after_focus,
                                "Last button",
                                true,
                                &palette,
                                |_, _| {},
                            )
                            .child("Last"),
                        ),
                )
        });
    });
    draw(&mut vcx);

    vcx.update(|window, cx| {
        textarea.update(cx, |state, cx| state.focus(window, cx));
    });
    draw(&mut vcx);

    press_key(&mut vcx, "shift-tab");
    assert!(
        vcx.update(|window, _| after_focus.is_focused(window)),
        "Shift+Tab on a first-position textarea must wrap within the dialog focus trap"
    );
    assert!(!vcx.update(|window, _| outside_focus.is_focused(window)));

    press_key(&mut vcx, "tab");
    assert!(
        vcx.update(|window, cx| textarea.read(cx).focus_handle(cx).is_focused(window)),
        "Tab from last control must wrap back to first-position textarea"
    );
    assert_eq!(
        textarea.read_with(&vcx, |state, _| state.value().to_string()),
        ""
    );

    press_key(&mut vcx, "escape");
    vcx.update(|window, cx| {
        let textarea = textarea.clone();
        let before_focus = before_focus.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let textarea = textarea.clone();
            let before_focus = before_focus.clone();
            dialog
                .title("Last Textarea Modal")
                .close_button(false)
                .keyboard(true)
                .child(
                    div()
                        .id("last-modal-body")
                        .p(px(8.))
                        .child(
                            accessible_button_with_focus(
                                div().id("boundary-first-btn"),
                                &before_focus,
                                "First button",
                                true,
                                &palette,
                                |_, _| {},
                            )
                            .child("First"),
                        )
                        .child(tab_traversable_textarea(
                            "boundary-last-ta",
                            Textarea::new(&textarea).aria_label("Last notes"),
                            cx,
                        )),
                )
        });
    });
    draw(&mut vcx);

    vcx.update(|window, cx| {
        textarea.update(cx, |state, cx| state.focus(window, cx));
    });
    draw(&mut vcx);

    press_key(&mut vcx, "tab");
    assert!(
        vcx.update(|window, _| before_focus.is_focused(window)),
        "Tab on a last-position textarea must wrap within the dialog focus trap"
    );
    assert!(!vcx.update(|window, _| outside_focus.is_focused(window)));
    assert_eq!(
        textarea.read_with(&vcx, |state, _| state.value().to_string()),
        ""
    );
}

#[gpui::test]
fn sidebar_navigation_shortcuts_footer_and_a11y_semantics(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let tree = a11y_tree(&mut vcx);
    let nav = find_node_by_element_id(&tree, "cadet-sidebar").expect("sidebar node");
    assert_eq!(nav["aria"]["role"], "Navigation");
    assert_eq!(nav["aria"]["label"], "Workspace navigation");

    let projects_heading =
        find_node_by_element_id(&tree, "sidebar-projects-heading").expect("projects heading");
    assert_eq!(projects_heading["aria"]["role"], "Heading");
    assert_eq!(projects_heading["aria"]["level"], 2);
    assert_eq!(projects_heading["aria"]["label"], "Projects");

    let expected_overdue_shortcut = view
        .read_with(&vcx, |w, cx| {
            w.shortcuts().primary_shortcut_label(
                cadet_desktop::shortcuts::CTX_APP,
                "go_overdue",
                cx,
            )
        })
        .expect("go_overdue shortcut");
    let expected_proj1_shortcut = view
        .read_with(&vcx, |w, cx| {
            w.shortcuts().primary_shortcut_label(
                cadet_desktop::shortcuts::CTX_APP,
                "go_project_1",
                cx,
            )
        })
        .expect("go_project_1 shortcut");
    let expected_legend_shortcut = view
        .read_with(&vcx, |w, cx| {
            w.shortcuts().primary_shortcut_label(
                cadet_desktop::shortcuts::CTX_APP,
                "show_legend",
                cx,
            )
        })
        .expect("show_legend shortcut");

    let active_btn = tab_until(&mut vcx, "sidebar-smart-active", false);
    assert_eq!(active_btn["aria"]["role"], "Button");
    assert_eq!(active_btn["aria"]["label"], "Active, 2 tasks, current");

    let overdue_btn = tab_until(&mut vcx, "sidebar-smart-overdue", false);
    assert_eq!(overdue_btn["aria"]["role"], "Button");
    assert_eq!(overdue_btn["aria"]["label"], "Overdue, 0 tasks");
    assert_eq!(
        overdue_btn["aria"]["keyboard_shortcut"],
        expected_overdue_shortcut
    );

    press_key(&mut vcx, "enter");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().nav.clone()),
        NavTarget::Smart(SmartView::Overdue)
    );
    let after_overdue = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_overdue).and_then(element_name),
        Some("cadet-window-root")
    );
    assert_eq!(
        find_node_by_element_id(&after_overdue, "sidebar-smart-overdue").unwrap()["aria"]["label"],
        "Overdue, 0 tasks, current"
    );

    let proj_btn = tab_until(&mut vcx, "sidebar-project-alpha", false);
    assert_eq!(proj_btn["aria"]["role"], "Button");
    assert_eq!(proj_btn["aria"]["label"], "Alpha Synthetic (ALP), 2 tasks");
    assert_eq!(
        proj_btn["aria"]["keyboard_shortcut"],
        expected_proj1_shortcut
    );
    press_key(&mut vcx, "space");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().nav.clone()),
        NavTarget::Project("alpha".into())
    );
    let after_proj = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_proj, "sidebar-project-alpha").unwrap()["aria"]["label"],
        "Alpha Synthetic (ALP), 2 tasks, current"
    );

    let shortcuts_btn = tab_until(&mut vcx, "sidebar-shortcuts-btn", false);
    assert_eq!(shortcuts_btn["aria"]["role"], "Button");
    assert_eq!(shortcuts_btn["aria"]["label"], "Shortcuts");
    assert_eq!(
        shortcuts_btn["aria"]["keyboard_shortcut"],
        expected_legend_shortcut
    );
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    let after_legend = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_legend).and_then(element_name),
        Some("sidebar-shortcuts-btn"),
        "Cancelling Legend opened from sidebar must restore focus to Shortcuts button"
    );

    let prefs_btn = tab_until(&mut vcx, "sidebar-prefs-btn", false);
    assert_eq!(prefs_btn["aria"]["role"], "Button");
    assert_eq!(prefs_btn["aria"]["label"], "Preferences");

    let theme_btn = tab_until(&mut vcx, "sidebar-theme-btn", false);
    assert_eq!(theme_btn["aria"]["role"], "Button");
    assert_eq!(theme_btn["aria"]["label"], "Theme: System");
    press_key(&mut vcx, "space");
    let after_theme = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_theme).and_then(element_name),
        Some("sidebar-theme-btn")
    );
    assert_eq!(
        find_node_by_element_id(&after_theme, "sidebar-theme-btn").unwrap()["aria"]["label"],
        "Theme: Dark"
    );

    let back_to_prefs = tab_until(&mut vcx, "sidebar-prefs-btn", true);
    assert_eq!(element_name(&back_to_prefs), Some("sidebar-prefs-btn"));
}

#[gpui::test]
fn list_header_filters_search_empty_and_undo_accessibility(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.select_nav(NavTarget::Project("alpha".into()), window, cx);
        });
    });
    draw(&mut vcx);

    let tree = a11y_tree(&mut vcx);
    let heading = find_node_by_element_id(&tree, "list-view-heading").expect("list heading");
    assert_eq!(heading["aria"]["role"], "Heading");
    assert_eq!(heading["aria"]["level"], 1);
    assert_eq!(heading["aria"]["label"], "Alpha Synthetic");

    let count = find_node_by_element_id(&tree, "list-view-count").expect("list count");
    assert_eq!(count["aria"]["role"], "Label");
    assert_eq!(count["aria"]["value"], "2 tasks");

    let toolbar = find_node_by_element_id(&tree, "list-filter-bar").expect("filter toolbar");
    assert_eq!(toolbar["aria"]["role"], "Toolbar");
    assert_eq!(toolbar["aria"]["label"], "Task filters");

    let refresh_btn = tab_until(&mut vcx, "list-refresh-btn", false);
    assert_eq!(refresh_btn["aria"]["role"], "Button");
    assert_eq!(refresh_btn["aria"]["label"], "Refresh workspace");

    let new_btn = tab_until(&mut vcx, "list-new-task-btn", false);
    assert_eq!(new_btn["aria"]["role"], "Button");
    assert_eq!(new_btn["aria"]["label"], "New task");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    let after_create_cancel = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_create_cancel).and_then(element_name),
        Some("list-new-task-btn")
    );

    let eligible = tab_until(&mut vcx, "filter-eligible", false);
    assert_eq!(eligible["aria"]["role"], "Button");
    assert_eq!(eligible["aria"]["label"], "Filter eligible tasks only");
    assert_eq!(eligible["aria"]["toggled"], "False");
    press_key(&mut vcx, "space");
    let after_elig = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_elig, "filter-eligible").unwrap()["aria"]["toggled"],
        "True"
    );

    let show_done = tab_until(&mut vcx, "filter-show-done", false);
    assert_eq!(show_done["aria"]["label"], "Show finished tasks");
    assert_eq!(show_done["aria"]["toggled"], "False");
    press_key(&mut vcx, "enter");
    let after_done = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_done, "filter-show-done").unwrap()["aria"]["toggled"],
        "True"
    );

    let prio = tab_until(&mut vcx, "filter-priority", false);
    assert_eq!(prio["aria"]["label"], "Filter by priority: All");
    press_key(&mut vcx, "space");
    let after_prio = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_prio, "filter-priority").unwrap()["aria"]["label"],
        "Filter by priority: High"
    );

    let tag = tab_until(&mut vcx, "filter-tag", false);
    assert_eq!(tag["aria"]["label"], "Filter by tag: All");
    press_key(&mut vcx, "enter");
    let after_tag = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_tag, "filter-tag").unwrap()["aria"]["label"],
        "Filter by tag: #a11y"
    );

    let clear = tab_until(&mut vcx, "filter-clear-btn", false);
    assert_eq!(clear["aria"]["label"], "Clear filters");
    press_key(&mut vcx, "enter");
    assert!(!view.read_with(&vcx, |w, _| w.model().is_filter_active()));
    let after_clear = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_clear).and_then(element_name),
        Some("cadet-window-root")
    );

    let search_node = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "SearchInput" && n["aria"]["label"] == "Filter tasks")
        .expect("search input with SearchInput role and Filter tasks label");
    assert_eq!(search_node["aria"]["role"], "SearchInput");

    vcx.update(|window, cx| {
        let input = view.read(cx).search_input().clone();
        input.update(cx, |s, cx| s.focus(window, cx));
    });
    vcx.simulate_input("no-such-task");
    draw(&mut vcx);
    let empty_tree = a11y_tree(&mut vcx);
    let empty_status =
        find_node_by_element_id(&empty_tree, "empty-tasks-status").expect("empty tasks status");
    assert_eq!(empty_status["aria"]["role"], "Status");
    assert_eq!(empty_status["aria"]["value"], "No tasks match your filters");
    assert_eq!(empty_status["aria"]["label"], "No tasks match your filters");
    let empty_hint =
        find_node_by_element_id(&empty_tree, "empty-tasks-hint").expect("empty tasks hint");
    assert_eq!(empty_hint["aria"]["role"], "Label");
    assert_eq!(
        empty_hint["aria"]["value"],
        "Try adjusting search or clearing active filter pills."
    );

    let empty_clear = tab_until(&mut vcx, "empty-clear-filters-btn", false);
    assert_eq!(empty_clear["aria"]["label"], "Clear filters");
    press_key(&mut vcx, "space");
    assert!(!view.read_with(&vcx, |w, _| w.model().is_filter_active()));
    let after_empty_clear = a11y_tree(&mut vcx);
    assert!(find_node_by_element_id(&after_empty_clear, "cadet-task-list-scroll").is_some());

    let first_task = view
        .read_with(&vcx, |w, _| w.model().selected_task().cloned())
        .unwrap();
    vcx.update(|_, cx| {
        view.update(cx, |w, cx| w.request_complete_task(first_task.clone(), cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .is_some_and(|p| p.can_undo)
    });

    let undo_btn = tab_until(&mut vcx, "list-undo-btn", false);
    assert_eq!(undo_btn["aria"]["role"], "Button");
    assert_eq!(
        undo_btn["aria"]["label"],
        "Undo last change in Alpha Synthetic"
    );
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .and_then(|p| p.tasks.iter().find(|t| t.summary.uid == first_task.uid))
                .is_some_and(|t| t.summary.state == "todo")
    });
    let after_undo = tab_until(&mut vcx, "list-refresh-btn", false);
    assert_eq!(element_name(&after_undo), Some("list-refresh-btn"));
}

#[gpui::test]
fn task_list_groups_sibling_controls_active_descendant_and_a11y_click(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.select_nav(NavTarget::Project("alpha".into()), window, cx);
        });
    });
    draw(&mut vcx);

    let tasks = view.read_with(&vcx, |w, _| {
        w.model()
            .project_snapshot("alpha")
            .unwrap()
            .tasks
            .iter()
            .map(|t| (t.summary.key.to_string(), t.summary.uid.clone()))
            .collect::<Vec<_>>()
    });
    let (_, uid1) = tasks.iter().find(|(k, _)| k == "ALP-1").unwrap().clone();
    let (_, uid2) = tasks.iter().find(|(k, _)| k == "ALP-2").unwrap().clone();
    let row1_id = format!("task-row-alpha-{uid1}");
    let row2_id = format!("task-row-alpha-{uid2}");
    let status1_id = format!("task-status-alpha-{uid1}");
    let item1_id = format!("task-item-alpha-{uid1}");
    let item2_id = format!("task-item-alpha-{uid2}");

    let tree = a11y_tree(&mut vcx);
    let list_node = find_node_by_element_id(&tree, "cadet-task-list-scroll").expect("task list");
    assert_eq!(list_node["aria"]["role"], "List");
    assert_eq!(list_node["aria"]["label"], "Tasks");

    let item1 = find_node_by_element_id(&tree, &item1_id).expect("task list item");
    assert_eq!(item1["aria"]["role"], "ListItem");
    assert_eq!(item1["aria"]["selected"], true);
    let item2 = find_node_by_element_id(&tree, &item2_id).expect("second task list item");
    assert_eq!(item2["aria"]["role"], "ListItem");
    assert_eq!(item2["aria"]["selected"], false);

    let row1 = find_node_by_element_id(&tree, &row1_id).expect("task row button");
    assert_eq!(row1["aria"]["role"], "Button");
    let row1_label = row1["aria"]["label"].as_str().unwrap();
    assert!(row1_label.contains("ALP-1"), "label={row1_label}");
    assert!(
        row1_label.contains("First synthetic task"),
        "label={row1_label}"
    );
    assert!(row1_label.contains("High priority"), "label={row1_label}");
    assert!(row1_label.contains("tags a11y"), "label={row1_label}");
    let row1_actions = row1["aria"]["on_action"].as_array().unwrap();
    assert!(
        row1_actions.iter().any(|a| a == "Click"),
        "Task row must expose explicit AccessKit Click action for VoiceOver activation"
    );
    assert_eq!(
        active_descendant_node(&tree).and_then(element_name),
        Some(row1_id.as_str()),
        "Root must point active_descendant_focus at selected task row"
    );

    press_key(&mut vcx, "j");
    let after_j = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_j, &item1_id).unwrap()["aria"]["selected"],
        false
    );
    assert_eq!(
        find_node_by_element_id(&after_j, &item2_id).unwrap()["aria"]["selected"],
        true
    );
    assert_eq!(
        active_descendant_node(&after_j).and_then(element_name),
        Some(row2_id.as_str())
    );

    let row1_selector: &'static str = Box::leak(row1_id.clone().into_boxed_str());
    let row1_bounds = vcx.debug_bounds(row1_selector).expect("row1 bounds");
    vcx.simulate_click(row1_bounds.center(), Modifiers::default());
    draw(&mut vcx);
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::List,
        "Single mouse click on task row must select without opening Detail"
    );
    assert_eq!(
        view.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.uid.clone())),
        Some(uid1.clone())
    );

    let group_header = tab_until(&mut vcx, "group-header-project:alpha:todo", false);
    assert_eq!(group_header["aria"]["role"], "Button");
    assert_eq!(group_header["aria"]["label"], "todo, 2 tasks");
    assert_eq!(group_header["aria"]["expanded"], true);
    press_key(&mut vcx, "space");
    let collapsed_tree = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&collapsed_tree, "group-header-project:alpha:todo").unwrap()["aria"]
            ["expanded"],
        false
    );
    assert!(find_node_by_element_id(&collapsed_tree, &row1_id).is_none());
    press_key(&mut vcx, "enter");
    let expanded_tree = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&expanded_tree, "group-header-project:alpha:todo").unwrap()["aria"]
            ["expanded"],
        true
    );

    let focused_row1 = tab_until(&mut vcx, &row1_id, false);
    assert_eq!(element_name(&focused_row1), Some(row1_id.as_str()));
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        matches!(w.model().route, Route::Detail(_)) && w.active_requests() == 0
    });
    let detail_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&detail_tree).and_then(element_name),
        Some("cadet-window-root"),
        "Opening Detail from a focused task row must land focus cleanly on cadet-window-root"
    );
    press_key(&mut vcx, "escape");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::List
    );

    let status1 = tab_until(&mut vcx, &status1_id, false);
    assert_eq!(status1["aria"]["role"], "Button");
    assert_eq!(status1["aria"]["label"], "Mark ALP-1 done, currently todo");
    press_key(&mut vcx, "space");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .and_then(|p| p.tasks.iter().find(|t| t.summary.uid == uid1))
                .is_some_and(|t| t.summary.state == "done")
    });
    let after_complete = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_complete).and_then(element_name),
        Some("cadet-window-root"),
        "Unmounting completed task status button must recover focus to cadet-window-root"
    );

    let show_done = tab_until(&mut vcx, "filter-show-done", false);
    assert_eq!(element_name(&show_done), Some("filter-show-done"));
    press_key(&mut vcx, "space");
    let status1_done = tab_until(&mut vcx, &status1_id, false);
    assert_eq!(
        status1_done["aria"]["label"],
        "Change state of ALP-1, currently done"
    );
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    let after_picker_cancel = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_picker_cancel).and_then(element_name),
        Some(status1_id.as_str()),
        "Cancelling State Picker opened from terminal task status button must restore focus to it"
    );
}

struct MultiRemoteNoticesHarness {
    notices: Vec<RemoteNotice>,
    window: Entity<CadetWindow>,
    palette: CadetPalette,
}

impl Render for MultiRemoteNoticesHarness {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let weak = self.window.downgrade();
        div().id("multi-remote-notices").size_full().children(
            self.notices
                .iter()
                .cloned()
                .map(|notice| render_remote_notice(notice, today(), &self.palette, &weak)),
        )
    }
}

#[gpui::test]
fn multiple_per_project_remote_notices_have_unique_a11y_ids_and_labels(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (cadet_win, _) = open_window(home, cx);
    let notices = vec![
        RemoteNotice {
            problem: RemoteProblem::new(ProblemKind::ProjectUnavailable, "project alpha offline"),
            message: "alpha is not available.".into(),
            synced_ms: None,
            source: Some("studio".into()),
            project_id: Some("alpha".into()),
        },
        RemoteNotice {
            problem: RemoteProblem::new(ProblemKind::NotServed, "project beta not served"),
            message: "beta is not served.".into(),
            synced_ms: None,
            source: Some("studio".into()),
            project_id: Some("beta".into()),
        },
        RemoteNotice {
            problem: RemoteProblem::new(ProblemKind::Unreachable, "standalone studio offline"),
            message: "studio is unreachable.".into(),
            synced_ms: None,
            source: None,
            project_id: Some("studio".into()),
        },
    ];
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|_| MultiRemoteNoticesHarness {
            notices,
            window: cadet_win,
            palette: CadetPalette::dark(),
        });
        Root::new(view, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.simulate_accessibility_activation();

    let tree = a11y_tree(&mut vcx);
    let btn_alpha = find_node_by_element_id(&tree, "remote-notice-source-studio-project-alpha")
        .expect("alpha notice button");
    assert_eq!(btn_alpha["aria"]["role"], "Button");
    assert_eq!(btn_alpha["aria"]["label"], "Try again for alpha");

    let btn_beta = find_node_by_element_id(&tree, "remote-notice-source-studio-project-beta")
        .expect("beta notice button");
    assert_eq!(btn_beta["aria"]["role"], "Button");
    assert_eq!(btn_beta["aria"]["label"], "Try again for beta");

    let btn_standalone = find_node_by_element_id(&tree, "remote-notice-project-studio")
        .expect("standalone notice button");
    assert_eq!(btn_standalone["aria"]["role"], "Button");
    assert_eq!(btn_standalone["aria"]["label"], "Try again for studio");

    let msg_alpha =
        find_node_by_element_id(&tree, "banner-remote-source-studio-project-alpha-message")
            .expect("alpha live message");
    assert_eq!(msg_alpha["aria"]["value"], "alpha is not available.");
    let msg_beta =
        find_node_by_element_id(&tree, "banner-remote-source-studio-project-beta-message")
            .expect("beta live message");
    assert_eq!(msg_beta["aria"]["value"], "beta is not served.");
}

#[gpui::test]
fn empty_workspace_exposes_no_projects_labels(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let (_view, mut vcx) = open_window(home, cx);

    let tree = a11y_tree(&mut vcx);
    let sidebar_empty =
        find_node_by_element_id(&tree, "sidebar-no-projects").expect("sidebar no-projects label");
    assert_eq!(sidebar_empty["aria"]["role"], "Label");
    assert_eq!(sidebar_empty["aria"]["value"], "No projects registered");

    let empty_hint =
        find_node_by_element_id(&tree, "empty-no-projects-hint").expect("empty setup hint");
    assert_eq!(empty_hint["aria"]["role"], "Label");
    assert!(
        empty_hint["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("Register a Markdown folder")
    );

    let cmd_md =
        find_node_by_element_id(&tree, "empty-no-projects-cmd-md").expect("markdown cli command");
    assert_eq!(cmd_md["aria"]["role"], "Label");
    assert_eq!(
        cmd_md["aria"]["value"],
        "cadet project add <id> --path <path>"
    );

    let cmd_db =
        find_node_by_element_id(&tree, "empty-no-projects-cmd-db").expect("local-db cli command");
    assert_eq!(cmd_db["aria"]["role"], "Label");
    assert_eq!(
        cmd_db["aria"]["value"],
        "cadet project add <id> --backend local-db"
    );
}

fn seed_rich_detail_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let proj_dir = root.join("alpha");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join("project.toml"),
        r#"[project]
id = "alpha"
name = "Alpha Synthetic"
prefix = "ALP"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "doing", "done"]
initial = "todo"
terminal = ["done"]

[[fields]]
name = "owner"
type = "str"
required = false

[[fields]]
name = "notes"
type = "text"
required = false

[[fields]]
name = "verified"
type = "bool"
required = false

[[fields]]
name = "tier"
type = "enum"
values = ["bronze", "silver", "gold"]
required = false

[[fields]]
name = "components"
type = "list<string>"
required = false
"#,
    )
    .unwrap();
    let mut reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(cadet_registry::Project {
        id: "alpha".into(),
        path: Some(proj_dir),
        place: None,
        backend: cadet_registry::BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.set_default("alpha").unwrap();
    reg.save().unwrap();

    let svc = CadetService::new(home.clone());
    let first = svc
        .create_task(
            "alpha",
            CreateDraft {
                title: "Parent task with fields".into(),
                priority: Some(Priority::from("high")),
                tags: vec!["a11y".into()],
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    svc.create_task(
        "alpha",
        CreateDraft {
            title: "Prerequisite candidate task".into(),
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    svc.create_task(
        "alpha",
        CreateDraft {
            parent: Some(cadet_core::TaskUid::parse(&first.created.uid).unwrap()),
            title: "Child subtask item".into(),
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    (dir, home)
}

#[gpui::test]
fn detail_breadcrumb_title_description_and_properties_accessibility(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let target = view
        .read_with(&vcx, |w, _| {
            w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .find(|t| t.summary.key.to_string() == "ALP-1")
                .map(cadet_desktop::state::AppModel::task_ref)
        })
        .expect("ALP-1");
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    let tree = a11y_tree(&mut vcx);
    let breadcrumb = find_node_by_element_id(&tree, "detail-breadcrumb").expect("breadcrumb");
    assert_eq!(breadcrumb["aria"]["role"], "Toolbar");
    assert_eq!(breadcrumb["aria"]["label"], "Task actions");

    let project_label =
        find_node_by_element_id(&tree, "detail-project-label").expect("project label");
    assert_eq!(project_label["aria"]["role"], "Label");
    assert_eq!(project_label["aria"]["value"], "Project: Alpha Synthetic");

    let sidebar = find_node_by_element_id(&tree, "detail-sidebar-scroll").expect("detail sidebar");
    assert_eq!(sidebar["aria"]["role"], "Complementary");
    assert_eq!(sidebar["aria"]["label"], "Task details");

    let desc_heading =
        find_node_by_element_id(&tree, "detail-description-heading").expect("description heading");
    assert_eq!(desc_heading["aria"]["role"], "Heading");
    assert_eq!(desc_heading["aria"]["level"], 2);
    assert_eq!(desc_heading["aria"]["label"], "Description");

    let title_input = tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["label"] == "Task title")
        .expect("Task title input");
    assert_eq!(title_input["aria"]["role"], "TextInput");

    let copy_key = tab_until(&mut vcx, "detail-copy-key-btn", false);
    assert_eq!(copy_key["aria"]["role"], "Button");
    assert_eq!(copy_key["aria"]["label"], "Copy task key ALP-1");
    press_key(&mut vcx, "space");
    let with_copy_toast = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&with_copy_toast, "toast-message").unwrap()["aria"]["value"],
        "Copied ALP-1"
    );

    let delete_btn = tab_until(&mut vcx, "detail-delete-btn", false);
    assert_eq!(delete_btn["aria"]["role"], "Button");
    assert_eq!(delete_btn["aria"]["label"], "Delete ALP-1");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    let after_del_cancel = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_del_cancel).and_then(element_name),
        Some("detail-delete-btn")
    );

    vcx.update(|window, cx| {
        let title = view.read(cx).detail_editor().unwrap().title_input.clone();
        title.update(cx, |s, cx| s.focus(window, cx));
    });
    vcx.simulate_input(" edited");
    draw(&mut vcx);
    let dirty_title_tree = a11y_tree(&mut vcx);
    let title_unsaved = find_node_by_element_id(&dirty_title_tree, "detail-title-unsaved")
        .expect("unsaved title label");
    assert_eq!(title_unsaved["aria"]["role"], "Label");
    assert_eq!(title_unsaved["aria"]["value"], "Unsaved title");

    let discard_title = tab_until(&mut vcx, "detail-title-discard-btn", false);
    assert_eq!(discard_title["aria"]["label"], "Discard title changes");
    press_key(&mut vcx, "enter");
    assert!(!view.read_with(&vcx, |w, _| w.detail_has_unsaved_edits()));

    let preview_btn = tab_until(&mut vcx, "detail-body-preview-btn", false);
    assert_eq!(preview_btn["aria"]["label"], "Preview description");
    assert_eq!(preview_btn["aria"]["toggled"], "True");

    let edit_btn = tab_until(&mut vcx, "detail-body-edit-btn", false);
    assert_eq!(edit_btn["aria"]["label"], "Edit description");
    assert_eq!(edit_btn["aria"]["toggled"], "False");

    let empty_body_btn = tab_until(&mut vcx, "detail-body-empty", false);
    assert_eq!(empty_body_btn["aria"]["role"], "Button");
    assert_eq!(empty_body_btn["aria"]["label"], "Add description");
    press_key(&mut vcx, "enter");
    assert!(view.read_with(&vcx, |w, _| w.detail_editor().unwrap().body_editing()));

    let edit_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&edit_tree).unwrap()["aria"]["label"],
        "Task description"
    );
    press_key(&mut vcx, "tab");
    let after_ta_tab = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_ta_tab).and_then(element_name),
        Some("detail-body-cancel-btn"),
        "Tab must leave Detail description textarea to Cancel without inserting a tab"
    );
    assert_eq!(
        view.read_with(&vcx, |w, cx| {
            w.detail_editor()
                .unwrap()
                .body_textarea
                .read(cx)
                .value()
                .to_string()
        }),
        ""
    );
    press_key(&mut vcx, "enter");
    assert!(!view.read_with(&vcx, |w, _| w.detail_editor().unwrap().body_editing()));

    let state_prop = tab_until(&mut vcx, "detail-prop-state", false);
    assert_eq!(state_prop["aria"]["label"], "State: todo");
    let prio_prop = tab_until(&mut vcx, "detail-prop-priority", false);
    assert_eq!(prio_prop["aria"]["label"], "Priority: High");
    let due_prop = tab_until(&mut vcx, "detail-prop-due", false);
    assert_eq!(due_prop["aria"]["label"], "Due: None");
    let edit_tags = tab_until(&mut vcx, "detail-edit-tags-btn", false);
    assert_eq!(edit_tags["aria"]["label"], "Edit tags");

    let tag_tree = a11y_tree(&mut vcx);
    let tag_label =
        find_node_by_element_id(&tag_tree, "detail-tag-label-0-a11y").expect("tag label node");
    assert_eq!(tag_label["aria"]["role"], "Label");
    assert_eq!(tag_label["aria"]["value"], "#a11y");

    let rm_tag = tab_until(&mut vcx, "detail-rm-tag-0-a11y", false);
    assert_eq!(rm_tag["aria"]["label"], "Remove tag #a11y");
    press_key(&mut vcx, "space");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && w.detail_editor().unwrap().detail.task.tags.is_empty()
    });
    let after_rm_tag = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_rm_tag, "detail-no-tags").unwrap()["aria"]["value"],
        "No tags"
    );

    let meta_created =
        find_node_by_element_id(&after_rm_tag, "detail-meta-created").expect("created meta row");
    assert_eq!(meta_created["aria"]["role"], "Label");
    assert!(
        meta_created["aria"]["value"]
            .as_str()
            .unwrap()
            .starts_with("Created: ")
    );

    let copy_path = tab_until(&mut vcx, "detail-copy-path-btn", false);
    assert!(
        copy_path["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Copy file path ")
    );
    press_key(&mut vcx, "space");
    let after_copy_path = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_copy_path, "toast-message").unwrap()["aria"]["value"],
        "Copied file path"
    );

    let back_btn = tab_until(&mut vcx, "detail-back-btn", false);
    assert_eq!(back_btn["aria"]["label"], "Back to task list");
    press_key(&mut vcx, "enter");
    assert_eq!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::List
    );
}

#[gpui::test]
fn detail_prerequisites_subtasks_custom_fields_and_pickers_accessibility(cx: &mut TestAppContext) {
    let (_dir, home) = seed_rich_detail_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let (task1, task2_uid, child_uid) = view.read_with(&vcx, |w, _| {
        let tasks = &w.model().project_snapshot("alpha").unwrap().tasks;
        let t1 = tasks
            .iter()
            .find(|t| t.summary.key.to_string() == "ALP-1")
            .unwrap();
        let t2 = tasks
            .iter()
            .find(|t| t.summary.key.to_string() == "ALP-2")
            .unwrap();
        let t3 = tasks
            .iter()
            .find(|t| t.summary.key.to_string() == "ALP-3")
            .unwrap();
        (
            cadet_desktop::state::AppModel::task_ref(t1),
            t2.summary.uid.clone(),
            t3.summary.uid.clone(),
        )
    });

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(task1.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    let add_prereq = tab_until(&mut vcx, "detail-add-prereq-btn", false);
    assert_eq!(add_prereq["aria"]["label"], "Add prerequisite");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let picker_tree = a11y_tree(&mut vcx);
    let picker_list =
        find_node_by_element_id(&picker_tree, "prereq-picker-scroll").expect("prereq listbox");
    assert_eq!(picker_list["aria"]["role"], "ListBox");
    assert_eq!(picker_list["aria"]["label"], "Available tasks");
    assert!(picker_list["aria"]["size_of_set"].as_u64().unwrap() >= 1);

    vcx.simulate_input("no-match-zzz");
    draw(&mut vcx);
    let empty_picker = a11y_tree(&mut vcx);
    let empty_msg =
        find_node_by_element_id(&empty_picker, "prereq-picker-empty").expect("empty prereq status");
    assert_eq!(empty_msg["aria"]["role"], "Status");
    assert_eq!(empty_msg["aria"]["value"], "No matching tasks available.");

    press_key(&mut vcx, "escape");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    let restored = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&restored).and_then(element_name),
        Some("detail-add-prereq-btn"),
        "Cancelling PrerequisitePicker must restore focus to Add prerequisite button"
    );

    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let opt2_id = format!("prereq-opt-0-{task2_uid}");
    let opt2 = tab_until(&mut vcx, &opt2_id, false);
    assert_eq!(opt2["aria"]["role"], "ListBoxOption");
    assert_eq!(opt2["aria"]["position_in_set"], 0);
    assert!(opt2["aria"].get("size_of_set").is_none());
    assert!(
        opt2["aria"]["label"]
            .as_str()
            .unwrap()
            .contains("ALP-2, Prerequisite candidate task")
    );
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.dependencies.len() == 1)
    });

    let prereq_nav_id = format!("detail-prereq-nav-0-{task2_uid}");
    let prereq_rm_id = format!("detail-remove-prereq-0-{task2_uid}");
    let prereq_tree = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&prereq_tree, "detail-prereq-count").unwrap()["aria"]["value"],
        "1 prerequisite"
    );
    let prereq_nav = tab_until(&mut vcx, &prereq_nav_id, false);
    assert!(
        prereq_nav["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Open prerequisite ALP-2")
    );
    let prereq_rm = tab_until(&mut vcx, &prereq_rm_id, false);
    assert_eq!(prereq_rm["aria"]["label"], "Remove prerequisite ALP-2");
    press_key(&mut vcx, "space");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.dependencies.is_empty())
    });

    let sub_tree = a11y_tree(&mut vcx);
    let sub_count_id = format!("sub-task-count-{}", task1.uid);
    let sub_count = find_node_by_element_id(&sub_tree, &sub_count_id).expect("subtask count");
    assert_eq!(sub_count["aria"]["role"], "Label");
    assert_eq!(sub_count["aria"]["value"], "0 of 1 sub-tasks done");
    let sub_list =
        find_node_by_element_id(&sub_tree, "detail-subtasks-list").expect("subtasks list");
    assert_eq!(sub_list["aria"]["role"], "List");
    let sub_link_id = format!("detail-link-{child_uid}");
    let sub_link = tab_until(&mut vcx, &sub_link_id, false);
    assert_eq!(sub_link["aria"]["role"], "Button");
    assert!(
        sub_link["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Open ALP-3, Child subtask item")
    );

    let bool_switch = tab_until(&mut vcx, "detail-field-bool-verified", false);
    assert_eq!(bool_switch["aria"]["role"], "Switch");
    assert_eq!(bool_switch["aria"]["label"], "verified");
    press_key(&mut vcx, "space");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .and_then(|e| e.detail.task.fields.get("verified"))
                == Some(&cadet_core::FieldValue::Bool(true))
    });
    let after_bool_toggle = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_bool_toggle).and_then(element_name),
        Some("detail-field-bool-verified"),
        "Keyboard toggling Bool custom field Switch must keep focus on the Switch"
    );

    let enum_trigger = tab_until(&mut vcx, "detail-field-enum-tier", false);
    assert_eq!(enum_trigger["aria"]["role"], "Button");
    assert_eq!(enum_trigger["aria"]["label"], "tier: Unset");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let enum_tree = a11y_tree(&mut vcx);
    let enum_listbox =
        find_node_by_element_id(&enum_tree, "detail-enum-picker").expect("enum listbox");
    assert_eq!(enum_listbox["aria"]["role"], "ListBox");
    assert_eq!(enum_listbox["aria"]["label"], "tier options");
    assert_eq!(enum_listbox["aria"]["size_of_set"], 3);
    assert_eq!(
        active_descendant_node(&enum_tree).and_then(element_name),
        Some("enum-opt-0-bronze")
    );

    press_key(&mut vcx, "down");
    let after_down = a11y_tree(&mut vcx);
    assert_eq!(
        active_descendant_node(&after_down).and_then(element_name),
        Some("enum-opt-1-silver")
    );

    press_key(&mut vcx, "space");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .and_then(|e| e.detail.task.fields.get("tier"))
                == Some(&cadet_core::FieldValue::Str("silver".into()))
    });

    let enum_trigger = tab_until(&mut vcx, "detail-field-enum-tier", false);
    assert_eq!(enum_trigger["aria"]["label"], "tier: silver");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let gold_opt = tab_until(&mut vcx, "enum-opt-2-gold", false);
    assert_eq!(gold_opt["aria"]["role"], "ListBoxOption");
    assert_eq!(gold_opt["aria"]["position_in_set"], 2);
    assert!(gold_opt["aria"].get("size_of_set").is_none());
    assert_eq!(gold_opt["aria"]["label"], "gold");
    press_key(&mut vcx, "up");
    let after_up_from_tab = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_up_from_tab).and_then(element_name),
        Some("detail-enum-picker")
    );
    assert_eq!(
        active_descendant_node(&after_up_from_tab).and_then(element_name),
        Some("enum-opt-0-bronze")
    );
    press_key(&mut vcx, "enter");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .and_then(|e| e.detail.task.fields.get("tier"))
                == Some(&cadet_core::FieldValue::Str("bronze".into()))
    });

    let enum_trigger = tab_until(&mut vcx, "detail-field-enum-tier", false);
    assert_eq!(enum_trigger["aria"]["label"], "tier: bronze");
    press_key(&mut vcx, "enter");
    let _ = tab_until(&mut vcx, "enum-opt-2-gold", false);
    press_key(&mut vcx, "enter");
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .and_then(|e| e.detail.task.fields.get("tier"))
                == Some(&cadet_core::FieldValue::Str("gold".into()))
    });
    let after_enum = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&after_enum, "detail-field-enum-tier").unwrap()["aria"]["label"],
        "tier: gold"
    );

    let clear_tier = tab_until(&mut vcx, "detail-field-clear-tier", false);
    assert_eq!(clear_tier["aria"]["label"], "Clear tier");
    press_key(&mut vcx, "space");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .and_then(|e| e.detail.task.fields.get("tier"))
                .is_none()
    });

    let notes_ta = view.read_with(&vcx, |w, _| {
        match w.detail_editor().unwrap().custom_fields.get("notes") {
            Some(cadet_desktop::views::detail::CustomFieldEditor::Text { textarea, .. }) => {
                textarea.clone()
            }
            _ => panic!("expected Text field notes"),
        }
    });
    vcx.update(|window, cx| {
        notes_ta.update(cx, |s, cx| s.focus(window, cx));
    });
    draw(&mut vcx);
    let notes_tree = a11y_tree(&mut vcx);
    assert_eq!(focused_node(&notes_tree).unwrap()["aria"]["label"], "notes");
    press_key(&mut vcx, "tab");
    assert!(
        !vcx.update(|window, cx| notes_ta.read(cx).focus_handle(cx).is_focused(window)),
        "Tab must leave custom Text field textarea"
    );
    assert_eq!(notes_ta.read_with(&vcx, |s, _| s.value().to_string()), "");

    let state_prop = tab_until(&mut vcx, "detail-prop-state", false);
    assert_eq!(state_prop["aria"]["label"], "State: todo");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| w.active_requests() == 0);
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let close_tree = a11y_tree(&mut vcx);
    let close_reason =
        find_node_by_element_id(&close_tree, "close-question-reason").expect("close reason label");
    assert_eq!(close_reason["aria"]["role"], "Label");
    assert!(
        !close_reason["aria"]["value"]
            .as_str()
            .unwrap_or("")
            .is_empty()
    );
    assert_eq!(
        focused_node(&close_tree).and_then(element_name),
        Some("close-cancel")
    );
    press_key(&mut vcx, "escape");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        view.read_with(&vcx, |w, _| w
            .detail_editor()
            .unwrap()
            .detail
            .task
            .state
            .clone()),
        "todo"
    );

    let _ = tab_until(&mut vcx, "detail-prop-state", false);
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| w.active_requests() == 0);
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let close_anyway = tab_until(&mut vcx, "close-anyway", false);
    assert_eq!(close_anyway["aria"]["label"], "Close anyway");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.state == "done")
    });
}

fn node_is_actionable(node: &Value) -> bool {
    node["aria"]
        .get("on_action")
        .and_then(|v| v.as_array())
        .is_some_and(|actions| {
            actions.iter().any(|a| a == "Focus") && actions.iter().any(|a| a == "Click")
        })
}

fn tab_collect_stops(vcx: &mut VisualTestContext, backwards: bool, limit: usize) -> Vec<String> {
    let key = if backwards { "shift-tab" } else { "tab" };
    let mut visited = Vec::with_capacity(limit);
    for _ in 0..limit {
        press_key(vcx, key);
        let tree = a11y_tree(vcx);
        if let Some(id) = focused_node(&tree).and_then(element_name) {
            visited.push(id.to_owned());
        }
    }
    visited
}

#[gpui::test]
fn detail_conflict_comparison_keyboard_a11y_disabled_retry_and_stale_guards(
    cx: &mut TestAppContext,
) {
    let (dir, home) = seed_workspace();
    let svc = CadetService::new(home.clone());
    let (view, mut vcx) = open_window(home, cx);

    let first_ref = view.read_with(&vcx, |w, _| {
        let row = &w.model().project_snapshot("alpha").unwrap().tasks[0];
        cadet_desktop::service::TaskRef {
            project_id: "alpha".into(),
            uid: row.summary.uid.clone(),
            key: row.summary.key.clone(),
        }
    });
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(first_ref.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.uid.as_str() == first_ref.uid)
    });
    draw(&mut vcx);

    let shared_prefix = "Shared context line for long conflict comparison.\n".repeat(12);
    assert!(shared_prefix.len() > 500);
    let mine_body = format!("{shared_prefix}Local draft line 1\n  Local indented suffix alpha");
    let disk_body = format!("{shared_prefix}Local draft line 1\n  External updated suffix beta");
    let task_file = std::fs::read_dir(dir.path().canonicalize().unwrap().join("alpha"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "md")
                && std::fs::read_to_string(path)
                    .unwrap_or_default()
                    .contains("First synthetic task")
        })
        .expect("markdown file for First synthetic task");

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.set_detail_body_editing(true, window, cx);
            let editor = w.detail_editor_mut().unwrap();
            let body = editor.body_textarea.clone();
            body.update(cx, |ta, cx| ta.set_value(mine_body.clone(), window, cx));
            editor.body_dirty = true;
            cx.notify();
        });
    });
    draw(&mut vcx);

    svc.change_task(
        "alpha",
        &first_ref.uid,
        cadet_app::TaskChanges {
            body: Some(disk_body.clone()),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();

    let saved_bytes = std::fs::read(&task_file).unwrap();
    let mut corrupt_bytes = saved_bytes.clone();
    corrupt_bytes.extend_from_slice(&[0xff, 0xfe]);
    std::fs::write(&task_file, &corrupt_bytes).unwrap();

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| {
            let editor = w.detail_editor_mut().unwrap();
            editor.conflict = Some(cadet_desktop::views::detail::ExternalConflict {
                latest_detail: None,
            });
            w.request_refresh_workspace(cx);
        });
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.conflict_load_error.is_some())
    });
    draw(&mut vcx);

    let err_tree = a11y_tree(&mut vcx);
    let banner =
        find_node_by_element_id(&err_tree, "detail-conflict-banner").expect("conflict banner");
    assert_eq!(banner["aria"]["role"], "Region");
    assert_eq!(banner["aria"]["label"], "External modification conflict");
    let cmp_region = find_node_by_element_id(&err_tree, "detail-conflict-comparison")
        .expect("comparison region");
    assert_eq!(cmp_region["aria"]["role"], "Region");
    assert_eq!(cmp_region["aria"]["label"], "Version comparison");
    let mine_heading =
        find_node_by_element_id(&err_tree, "detail-conflict-heading-mine").expect("mine heading");
    assert_eq!(mine_heading["aria"]["role"], "Heading");
    assert_eq!(mine_heading["aria"]["level"], 3);
    assert_eq!(mine_heading["aria"]["label"], "Yours");
    let other_heading =
        find_node_by_element_id(&err_tree, "detail-conflict-heading-other").expect("other heading");
    assert_eq!(other_heading["aria"]["role"], "Heading");
    assert_eq!(other_heading["aria"]["level"], 3);
    assert_eq!(other_heading["aria"]["label"], "On disk");
    let other_status =
        find_node_by_element_id(&err_tree, "detail-conflict-other-status").expect("error status");
    assert_eq!(other_status["aria"]["role"], "Status");
    assert!(
        other_status["aria"]["value"]
            .as_str()
            .unwrap_or("")
            .contains("Could not read the latest version")
    );

    let copy_mine =
        find_node_by_element_id(&err_tree, "detail-conflict-copy-mine").expect("copy mine");
    assert_eq!(copy_mine["aria"]["role"], "Button");
    assert_eq!(copy_mine["aria"]["label"], "Copy your version");
    assert!(node_is_actionable(copy_mine));

    for (id, label) in [
        ("detail-conflict-copy-other", "Copy version on disk"),
        ("detail-conflict-reload-btn", "Reload"),
        ("detail-conflict-keep-btn", "Keep Mine"),
    ] {
        let node = find_node_by_element_id(&err_tree, id).expect(id);
        assert_eq!(node["aria"]["role"], "Button");
        assert_eq!(node["aria"]["label"], label);
        assert!(
            !node_is_actionable(node),
            "{id} must be disabled/non-actionable while other version failed to load"
        );
    }

    let retry_btn =
        find_node_by_element_id(&err_tree, "detail-conflict-retry-btn").expect("retry button");
    assert_eq!(retry_btn["aria"]["role"], "Button");
    assert_eq!(retry_btn["aria"]["label"], "Retry loading comparison");
    assert!(node_is_actionable(retry_btn));

    let forward_stops = tab_collect_stops(&mut vcx, false, 35);
    for disabled_id in [
        "detail-conflict-copy-other",
        "detail-conflict-reload-btn",
        "detail-conflict-keep-btn",
    ] {
        assert!(
            !forward_stops.iter().any(|id| id == disabled_id),
            "Tab must skip disabled {disabled_id}, visited: {forward_stops:?}"
        );
    }
    assert!(
        forward_stops
            .iter()
            .any(|id| id == "detail-conflict-retry-btn")
    );
    assert!(
        forward_stops
            .iter()
            .any(|id| id == "detail-conflict-copy-mine")
    );

    let _ = tab_until(&mut vcx, "detail-conflict-copy-mine", false);
    vcx.write_to_clipboard(gpui::ClipboardItem::new_string(
        "sentinel-before-enter".into(),
    ));
    press_key(&mut vcx, "enter");
    assert_eq!(
        vcx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(mine_body.as_str()),
        "Enter on Copy yours must copy verbatim local draft"
    );
    assert!(
        !vcx.update(|window, cx| window.has_active_dialog(cx)),
        "Enter on Copy yours must not leak into pickers or dialogs"
    );
    assert!(matches!(
        view.read_with(&vcx, |w, _| w.model().route.clone()),
        Route::Detail(_)
    ));

    let _ = tab_until(&mut vcx, "detail-conflict-retry-btn", true);
    std::fs::write(&task_file, &saved_bytes).unwrap();
    press_key(&mut vcx, "space");
    let post_retry_tree = a11y_tree(&mut vcx);
    assert!(
        post_retry_tree["gpui_focus"].as_str().is_some(),
        "focus must remain valid when Retry load unmounts on activation"
    );
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor().is_some_and(|e| {
                e.conflict
                    .as_ref()
                    .is_some_and(|c| c.latest_detail.is_some())
            })
    });
    draw(&mut vcx);

    let avail_tree = a11y_tree(&mut vcx);
    assert!(
        find_node_by_element_id(&avail_tree, "detail-conflict-retry-btn").is_none(),
        "Retry load button must unmount once comparison succeeds"
    );
    let mine_cell =
        find_node_by_element_id(&avail_tree, "detail-conflict-field-0-mine").expect("mine cell");
    assert_eq!(mine_cell["aria"]["role"], "Label");
    assert_eq!(
        mine_cell["aria"]["value"].as_str(),
        Some(format!("Yours, Description: {mine_body}").as_str()),
        "mine AccessKit value must expose complete differing suffix beyond 500 chars"
    );
    let other_cell =
        find_node_by_element_id(&avail_tree, "detail-conflict-field-0-other").expect("other cell");
    assert_eq!(other_cell["aria"]["role"], "Label");
    assert_eq!(
        other_cell["aria"]["value"].as_str(),
        Some(format!("On disk, Description: {disk_body}").as_str()),
        "other AccessKit value must expose complete differing suffix beyond 500 chars"
    );
    for enabled_id in [
        "detail-conflict-copy-mine",
        "detail-conflict-copy-other",
        "detail-conflict-reload-btn",
        "detail-conflict-keep-btn",
    ] {
        let node = find_node_by_element_id(&avail_tree, enabled_id).expect(enabled_id);
        assert!(
            node_is_actionable(node),
            "{enabled_id} must become actionable once comparison loads"
        );
    }

    let _ = tab_until(&mut vcx, "detail-conflict-copy-other", false);
    vcx.write_to_clipboard(gpui::ClipboardItem::new_string(
        "sentinel-before-space".into(),
    ));
    press_key(&mut vcx, "space");
    assert_eq!(
        vcx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(disk_body.as_str()),
        "Space on Copy on disk must copy verbatim disk text"
    );
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));

    let disk_body_v2 = "Newer disk revision written after comparison opened";
    svc.change_task(
        "alpha",
        &first_ref.uid,
        cadet_app::TaskChanges {
            body: Some(disk_body_v2.into()),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();

    let _ = tab_until(&mut vcx, "detail-conflict-reload-btn", true);
    let _ = tab_until(&mut vcx, "detail-conflict-keep-btn", false);
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor().is_some_and(|e| {
                e.conflict.as_ref().is_some_and(|c| {
                    c.latest_detail
                        .as_ref()
                        .is_some_and(|d| d.task.body == disk_body_v2)
                })
            })
    });
    draw(&mut vcx);
    assert_eq!(
        svc.load_task_detail("alpha", &first_ref.uid)
            .unwrap()
            .task
            .body,
        disk_body_v2,
        "Keep Mine against stale shown revision must not overwrite newer disk revision"
    );
    let refreshed_tree = a11y_tree(&mut vcx);
    assert!(
        find_node_by_element_id(&refreshed_tree, "detail-conflict-field-0-other")
            .expect("updated other cell")["aria"]["value"]
            .as_str()
            .unwrap_or("")
            .contains(disk_body_v2)
    );

    let _ = tab_until(&mut vcx, "detail-conflict-keep-btn", false);
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.conflict.is_none() && !e.is_dirty())
    });
    let resolved_tree = a11y_tree(&mut vcx);
    assert!(
        resolved_tree["gpui_focus"].as_str().is_some(),
        "focus must remain valid after resolving conflict with Keep Mine"
    );
    assert_eq!(
        svc.load_task_detail("alpha", &first_ref.uid)
            .unwrap()
            .task
            .body,
        mine_body
    );
}
