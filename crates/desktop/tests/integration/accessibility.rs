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

fn seed_required_fields_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let alpha_dir = root.join("alpha");
    let beta_dir = root.join("beta");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::create_dir_all(&beta_dir).unwrap();
    std::fs::write(
        alpha_dir.join("project.toml"),
        r#"[project]
id = "alpha"
name = "Alpha Required"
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
required = true

[[fields]]
name = "notes"
type = "text"
required = true

[[fields]]
name = "approved"
type = "bool"
required = true

[[fields]]
name = "tier"
type = "enum"
values = ["bronze", "silver", "gold"]
required = true
"#,
    )
    .unwrap();
    std::fs::write(
        beta_dir.join("project.toml"),
        r#"[project]
id = "beta"
name = "Beta Plain"
prefix = "BET"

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
        path: Some(alpha_dir),
        place: None,
        backend: cadet_registry::BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.upsert_project(cadet_registry::Project {
        id: "beta".into(),
        path: Some(beta_dir),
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
        "beta",
        CreateDraft {
            title: "Existing beta task".into(),
            tags: vec!["existing".into()],
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    (dir, home)
}

#[gpui::test]
fn quick_create_modal_keyboard_popovers_required_fields_and_leave_dialog_accessibility(
    cx: &mut TestAppContext,
) {
    let (_dir, home) = seed_required_fields_workspace();
    let (view, mut vcx) = open_window(home, cx);

    let new_btn = tab_until(&mut vcx, "list-new-task-btn", false);
    assert_eq!(new_btn["aria"]["label"], "New task");
    press_key(&mut vcx, "enter");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let open_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&open_tree).unwrap()["aria"]["label"],
        "Task title"
    );
    assert_eq!(
        focused_node(&open_tree).unwrap()["aria"]["role"],
        "TextInput"
    );

    let project_pill = tab_until(&mut vcx, "create-project-pill", false);
    assert_eq!(project_pill["aria"]["role"], "Button");
    assert_eq!(project_pill["aria"]["label"], "Project: Alpha Required");
    assert_eq!(project_pill["aria"]["expanded"], false);
    press_key(&mut vcx, "enter");
    let proj_open = a11y_tree(&mut vcx);
    assert_eq!(
        find_node_by_element_id(&proj_open, "create-project-pill").unwrap()["aria"]["expanded"],
        true
    );
    let proj_list =
        find_node_by_element_id(&proj_open, "create-project-options").expect("project listbox");
    assert_eq!(proj_list["aria"]["role"], "ListBox");
    assert_eq!(proj_list["aria"]["size_of_set"], 2);
    let proj_opt0 =
        find_node_by_element_id(&proj_open, "create-project-opt-0-alpha").expect("alpha option");
    assert_eq!(proj_opt0["aria"]["role"], "ListBoxOption");
    assert_eq!(proj_opt0["aria"]["position_in_set"], 0);
    assert!(proj_opt0["aria"].get("size_of_set").is_none());
    press_key(&mut vcx, "escape");
    assert!(
        vcx.update(|window, cx| window.has_active_dialog(cx)),
        "Escape must close popover before cancelling Quick Create"
    );
    let after_proj_esc = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_proj_esc).and_then(element_name),
        Some("create-project-pill")
    );

    let literal_sw = tab_until(&mut vcx, "create-literal-toggle", false);
    assert_eq!(literal_sw["aria"]["role"], "Switch");
    assert_eq!(literal_sw["aria"]["label"], "Literal title");

    press_key(&mut vcx, "tab");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).unwrap()["aria"]["label"],
        "Task title"
    );
    vcx.simulate_input("Synthetic a11y created task");
    draw(&mut vcx);

    press_key(&mut vcx, "tab");
    let body_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&body_tree).unwrap()["aria"]["label"],
        "Task description"
    );
    press_key(&mut vcx, "tab");
    let after_body_tab = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_body_tab).and_then(element_name),
        Some("create-state-pill"),
        "Tab must leave Quick Create description textarea without trapping focus"
    );

    press_key(&mut vcx, "enter");
    let state_doing = tab_until(&mut vcx, "create-state-opt-1-doing", false);
    assert_eq!(state_doing["aria"]["role"], "ListBoxOption");
    assert_eq!(state_doing["aria"]["label"], "doing");
    press_key(&mut vcx, "enter");
    let after_state = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_state).and_then(element_name),
        Some("create-state-pill")
    );
    assert_eq!(
        find_node_by_element_id(&after_state, "create-state-pill").unwrap()["aria"]["label"],
        "State: doing"
    );

    let prio_pill = tab_until(&mut vcx, "create-priority-pill", false);
    assert_eq!(prio_pill["aria"]["expanded"], false);
    press_key(&mut vcx, "space");
    let prio_high = tab_until(&mut vcx, "create-priority-opt-0-High", false);
    assert_eq!(prio_high["aria"]["role"], "ListBoxOption");
    press_key(&mut vcx, "space");
    let after_prio = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_prio).and_then(element_name),
        Some("create-priority-pill")
    );
    assert_eq!(
        find_node_by_element_id(&after_prio, "create-priority-pill").unwrap()["aria"]["label"],
        "Priority: High"
    );

    let due_pill = tab_until(&mut vcx, "create-due-pill", false);
    assert_eq!(due_pill["aria"]["expanded"], false);
    press_key(&mut vcx, "enter");
    let due_open = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&due_open).unwrap()["aria"]["label"],
        "Due date"
    );
    let due_preset = tab_until(&mut vcx, "create-due-preset-today", false);
    assert_eq!(due_preset["aria"]["label"], "Set due date to today");
    press_key(&mut vcx, "enter");
    let due_preview_tree = a11y_tree(&mut vcx);
    let due_preview =
        find_node_by_element_id(&due_preview_tree, "create-due-preview").expect("due preview");
    assert_eq!(due_preview["aria"]["role"], "Status");
    assert!(
        due_preview["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("2026-08-10")
    );
    press_key(&mut vcx, "escape");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("create-due-pill")
    );

    let _ = tab_until(&mut vcx, "create-tags-pill", false);
    press_key(&mut vcx, "enter");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).unwrap()["aria"]["label"],
        "Add tag"
    );
    vcx.simulate_input("ux");
    press_key(&mut vcx, "enter");
    let tag_chk = tab_until(&mut vcx, "create-tag-opt-0-ux", false);
    assert_eq!(tag_chk["aria"]["role"], "CheckBox");
    assert_eq!(tag_chk["aria"]["toggled"], "True");
    press_key(&mut vcx, "escape");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("create-tags-pill")
    );

    let req_tree = a11y_tree(&mut vcx);
    let req_heading = find_node_by_element_id(&req_tree, "create-required-fields-heading")
        .expect("required fields heading");
    assert_eq!(req_heading["aria"]["role"], "Heading");
    assert_eq!(req_heading["aria"]["level"], 2);
    assert_eq!(req_heading["aria"]["label"], "Required Custom Fields");

    for _ in 0..10 {
        press_key(&mut vcx, "tab");
        if focused_node(&a11y_tree(&mut vcx)).and_then(|n| n["aria"]["label"].as_str())
            == Some("owner, required")
        {
            break;
        }
    }
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).unwrap()["aria"]["label"],
        "owner, required"
    );
    vcx.simulate_input("kim");
    draw(&mut vcx);

    press_key(&mut vcx, "tab");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).unwrap()["aria"]["label"],
        "notes, required"
    );
    vcx.simulate_input("Required notes");
    draw(&mut vcx);
    press_key(&mut vcx, "tab");
    let after_req_ta = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_req_ta).and_then(element_name),
        Some("create-req-bool-2-approved-true"),
        "Tab must leave required Text field textarea onto Bool RadioButton"
    );
    assert_eq!(
        focused_node(&after_req_ta).unwrap()["aria"]["role"],
        "RadioButton"
    );
    assert_eq!(
        focused_node(&after_req_ta).unwrap()["aria"]["toggled"],
        "False"
    );
    press_key(&mut vcx, "space");
    assert_eq!(
        find_node_by_element_id(&a11y_tree(&mut vcx), "create-req-bool-2-approved-true").unwrap()["aria"]
            ["toggled"],
        "True"
    );

    let req_enum = tab_until(&mut vcx, "create-req-enum-3-tier", false);
    assert_eq!(req_enum["aria"]["expanded"], false);
    press_key(&mut vcx, "enter");
    let req_enum_open = a11y_tree(&mut vcx);
    let req_enum_list =
        find_node_by_element_id(&req_enum_open, "create-req-enum-opts-3-tier").expect("enum list");
    assert_eq!(req_enum_list["aria"]["role"], "ListBox");
    assert_eq!(req_enum_list["aria"]["size_of_set"], 3);
    press_key(&mut vcx, "escape");
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("create-req-enum-3-tier")
    );
    press_key(&mut vcx, "enter");
    let gold_opt = tab_until(&mut vcx, "create-req-enum-3-tier-opt-2-gold", false);
    assert_eq!(gold_opt["aria"]["role"], "ListBoxOption");
    press_key(&mut vcx, "enter");
    let after_req_enum = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_req_enum).and_then(element_name),
        Some("create-req-enum-3-tier")
    );
    assert_eq!(
        find_node_by_element_id(&after_req_enum, "create-req-enum-3-tier").unwrap()["aria"]["label"],
        "tier, required: gold"
    );

    let cancel_btn = tab_until(&mut vcx, "create-cancel-btn", false);
    assert_eq!(cancel_btn["aria"]["label"], "Cancel");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    draw(&mut vcx);
    let leave_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&leave_tree).and_then(element_name),
        Some("leave-dialog")
    );
    assert_eq!(focused_node(&leave_tree).unwrap()["aria"]["role"], "Group");
    let leave_head = find_node_by_element_id(&leave_tree, "leave-dialog-unsaved-headline")
        .expect("leave dialog headline");
    assert_eq!(leave_head["aria"]["role"], "Heading");
    assert_eq!(leave_head["aria"]["label"], "Create this task first?");
    let leave_detail =
        find_node_by_element_id(&leave_tree, "leave-dialog-detail-0").expect("leave detail");
    assert_eq!(leave_detail["aria"]["role"], "Label");

    let stay_btn = tab_until(&mut vcx, "leave-stay-btn", false);
    assert_eq!(stay_btn["aria"]["label"], "Cancel");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    draw(&mut vcx);
    assert!(
        vcx.update(|window, cx| window.has_active_dialog(cx)),
        "Enter on LeaveDialog Cancel button must stay in Quick Create and not fire Save"
    );
    assert!(
        view.read_with(&vcx, |w, _| {
            w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .is_empty()
        }),
        "LeaveDialog Cancel must not create the task"
    );

    let submit_btn = tab_until(&mut vcx, "create-submit-btn", false);
    assert_eq!(submit_btn["aria"]["label"], "Create Task");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .is_some_and(|p| p.tasks.len() == 1)
    });
    let created = view.read_with(&vcx, |w, _| {
        w.model().project_snapshot("alpha").unwrap().tasks[0]
            .summary
            .clone()
    });
    assert_eq!(created.title, "Synthetic a11y created task");
    assert_eq!(created.state, "doing");
    assert_eq!(created.priority, Priority::from("high"));
    assert_eq!(created.due.as_deref(), Some("2026-08-10"));
    assert_eq!(created.tags, vec!["ux".to_string()]);
}

#[gpui::test]
fn triage_pickers_delete_confirm_and_undo_dialog_accessibility(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home.clone(), cx);

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            w.select_nav(NavTarget::Project("alpha".into()), window, cx);
        });
    });
    draw(&mut vcx);

    press_key(&mut vcx, "s");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let state_tree = a11y_tree(&mut vcx);
    let state_list =
        find_node_by_element_id(&state_tree, "triage-state-picker").expect("state listbox");
    assert_eq!(state_list["aria"]["role"], "ListBox");
    assert_eq!(state_list["aria"]["size_of_set"], 3);
    assert_eq!(
        active_descendant_node(&state_tree).and_then(element_name),
        Some("state-opt-0-todo")
    );
    let state_done = tab_until(&mut vcx, "state-opt-2-done", false);
    assert_eq!(state_done["aria"]["role"], "ListBoxOption");
    assert_eq!(state_done["aria"]["position_in_set"], 2);
    assert!(state_done["aria"].get("size_of_set").is_none());
    press_key(&mut vcx, "up");
    let after_state_up = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&after_state_up).and_then(element_name),
        Some("triage-state-picker")
    );
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "space");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .any(|t| t.summary.key.to_string() == "ALP-1" && t.summary.state == "doing")
    });

    press_key(&mut vcx, "p");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let prio_tree = a11y_tree(&mut vcx);
    let prio_list =
        find_node_by_element_id(&prio_tree, "triage-priority-picker").expect("priority listbox");
    assert_eq!(prio_list["aria"]["role"], "ListBox");
    assert_eq!(prio_list["aria"]["size_of_set"], 3);
    let prio_low = tab_until(&mut vcx, "priority-opt-2-Low", false);
    assert_eq!(prio_low["aria"]["role"], "ListBoxOption");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .any(|t| {
                    t.summary.key.to_string() == "ALP-1"
                        && t.summary.priority == Priority::from("low")
                })
    });

    press_key(&mut vcx, "d");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let due_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&due_tree).unwrap()["aria"]["label"],
        "Due date"
    );
    vcx.simulate_input("not-a-valid-date");
    draw(&mut vcx);
    let invalid_due = a11y_tree(&mut vcx);
    let hint_node =
        find_node_by_element_id(&invalid_due, "due-picker-enter-hint").expect("due hint");
    assert_eq!(hint_node["aria"]["role"], "Status");
    assert!(
        hint_node["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("Enter will not save")
    );
    let apply_disabled = find_node_by_element_id(&invalid_due, "due-save-btn").expect("apply btn");
    assert_eq!(apply_disabled["aria"]["role"], "Button");
    assert_eq!(apply_disabled["aria"]["label"], "Apply");
    let due_cancel = tab_until(&mut vcx, "due-cancel-btn", false);
    assert_eq!(due_cancel["aria"]["label"], "Cancel");
    press_key(&mut vcx, "tab");
    assert_ne!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("due-save-btn"),
        "Disabled Apply button must not receive Tab focus while due input is invalid"
    );

    let due_today = tab_until(&mut vcx, "due-preset-0", false);
    assert_eq!(due_today["aria"]["role"], "Button");
    assert!(
        due_today["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Today")
    );
    press_key(&mut vcx, "space");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .any(|t| {
                    t.summary.key.to_string() == "ALP-1"
                        && t.summary.due.as_deref() == Some("2026-08-10")
                })
    });

    press_key(&mut vcx, "t");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).unwrap()["aria"]["label"],
        "Add tag"
    );
    let a11y_chk = tab_until(&mut vcx, "tag-opt-0-a11y", false);
    assert_eq!(a11y_chk["aria"]["role"], "CheckBox");
    assert_eq!(a11y_chk["aria"]["toggled"], "True");
    press_key(&mut vcx, "space");
    assert_eq!(
        find_node_by_element_id(&a11y_tree(&mut vcx), "tag-opt-0-a11y").unwrap()["aria"]["toggled"],
        "False"
    );
    let save_tags = tab_until(&mut vcx, "tag-save-btn", false);
    assert_eq!(save_tags["aria"]["label"], "Save Tags");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .any(|t| t.summary.key.to_string() == "ALP-1" && t.summary.tags.is_empty())
    });

    press_key(&mut vcx, "shift-cmd-backspace");
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let del_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&del_tree).and_then(element_name),
        Some("triage-delete-confirm")
    );
    assert_eq!(focused_node(&del_tree).unwrap()["aria"]["role"], "Group");
    assert_eq!(
        find_node_by_element_id(&del_tree, "delete-task-key").unwrap()["aria"]["value"],
        "ALP-1"
    );
    assert_eq!(
        find_node_by_element_id(&del_tree, "delete-task-title").unwrap()["aria"]["role"],
        "Heading"
    );
    assert_eq!(
        find_node_by_element_id(&del_tree, "delete-task-note").unwrap()["aria"]["role"],
        "Label"
    );
    let del_cancel = tab_until(&mut vcx, "delete-cancel-btn", false);
    assert_eq!(del_cancel["aria"]["label"], "Cancel");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        view.read_with(&vcx, |w, _| {
            w.model().project_snapshot("alpha").unwrap().tasks.len()
        }),
        2,
        "Enter on DeleteConfirm Cancel button must not delete the task"
    );

    let svc = CadetService::new(home);
    svc.create_task(
        "alpha",
        CreateDraft {
            title: "External CLI task".into(),
            ..Default::default()
        },
        today(),
    )
    .unwrap();
    vcx.update(|_, cx| {
        view.update(cx, |w, cx| w.request_refresh_workspace(cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && w.model().project_snapshot("alpha").unwrap().tasks.len() == 3
    });

    press_key(&mut vcx, "cmd-z");
    wait_for(&mut vcx, &view, |w| w.active_requests() == 0);
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    let undo_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&undo_tree).and_then(element_name),
        Some("undo-dialog")
    );
    assert_eq!(focused_node(&undo_tree).unwrap()["aria"]["role"], "Group");
    let undo_head =
        find_node_by_element_id(&undo_tree, "undo-dialog-headline").expect("undo headline");
    assert_eq!(undo_head["aria"]["role"], "Heading");
    assert_eq!(undo_head["aria"]["level"], 2);
    let undo_detail =
        find_node_by_element_id(&undo_tree, "undo-dialog-detail-0").expect("undo detail");
    assert_eq!(undo_detail["aria"]["role"], "Label");

    let undo_confirm = tab_until(&mut vcx, "undo-confirm-btn", false);
    assert_eq!(undo_confirm["aria"]["label"], "Take Back");
    press_key(&mut vcx, "enter");
    vcx.executor()
        .advance_clock(*gpui_component::dialog::ANIMATION_DURATION);
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0 && w.model().project_snapshot("alpha").unwrap().tasks.len() == 2
    });
}

#[gpui::test]
fn settings_window_sources_view_and_shortcutkit_v0_2_accessibility(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let (view, mut vcx) = open_window(home, cx);

    press_key(&mut vcx, "shift-/");
    let legend_tree = a11y_tree(&mut vcx);
    let has_dialog = legend_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .any(|n| n["aria"]["role"] == "Dialog");
    assert!(has_dialog, "Shortcut legend must expose Dialog role");
    press_key(&mut vcx, "escape");

    press_key(&mut vcx, "cmd-k");
    let pal_tree = a11y_tree(&mut vcx);
    let pal_search = pal_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "SearchInput");
    assert!(
        pal_search.is_some(),
        "Command palette must expose SearchInput under gpui-shortcutkit 0.2.0"
    );
    let pal_listbox = pal_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "ListBox");
    assert!(
        pal_listbox.is_some(),
        "Command palette must expose ListBox under gpui-shortcutkit 0.2.0"
    );
    press_key(&mut vcx, "escape");

    vcx.update(|_, cx| {
        view.update(cx, |w, cx| w.open_preferences(cx));
    });
    vcx.run_until_parked();
    let settings_handle = view
        .read_with(&vcx, |w, _| w.settings_controller().slot().handle())
        .expect("settings window handle");
    let mut settings_vcx = VisualTestContext::from_window(settings_handle, cx);
    settings_vcx.simulate_accessibility_activation();
    draw(&mut settings_vcx);

    let settings_tree = a11y_tree(&mut settings_vcx);
    let nav_toolbar =
        find_node_by_element_id(&settings_tree, "settings-nav-toolbar").expect("settings toolbar");
    assert_eq!(nav_toolbar["aria"]["role"], "Toolbar");
    assert_eq!(nav_toolbar["aria"]["label"], "Preferences sections");

    let shortcuts_btn = settings_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "Button" && n["aria"]["label"] == "Shortcuts, current")
        .expect("Shortcuts current button");
    assert_eq!(shortcuts_btn["aria"]["label"], "Shortcuts, current");

    let theme_group =
        find_node_by_element_id(&settings_tree, "settings-theme-group").expect("theme group");
    assert_eq!(theme_group["aria"]["role"], "Group");
    assert_eq!(theme_group["aria"]["label"], "Theme");

    let search_input = settings_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "SearchInput")
        .expect("gpui-shortcutkit 0.2.0 settings SearchInput");
    assert_eq!(search_input["aria"]["label"], "Search shortcuts");

    let context_tablist = settings_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "TabList" && n["aria"]["label"] == "Shortcut contexts")
        .or_else(|| {
            settings_tree["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|n| {
                    n["aria"]["role"] == "TabList"
                        && element_name(n) != Some("cadet-settings-theme")
                })
        });
    assert!(
        context_tablist.is_some(),
        "gpui-shortcutkit 0.2.0 settings must expose shortcut context picker TabList"
    );
    let recorder_buttons: Vec<&Value> = settings_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .filter(|n| {
            n["aria"]["role"] == "Button"
                && n["aria"]["label"]
                    .as_str()
                    .is_some_and(|l| l.contains("shortcut"))
        })
        .collect();
    assert!(
        !recorder_buttons.is_empty(),
        "gpui-shortcutkit 0.2.0 settings must expose named shortcut recorder buttons"
    );

    let sources_btn = settings_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "Button" && n["aria"]["label"] == "Sources")
        .expect("Sources button");
    assert_eq!(sources_btn["aria"]["role"], "Button");

    for _ in 0..10 {
        press_key(&mut settings_vcx, "tab");
        if focused_node(&a11y_tree(&mut settings_vcx)).and_then(|n| n["aria"]["label"].as_str())
            == Some("Sources")
        {
            break;
        }
    }
    assert_eq!(
        focused_node(&a11y_tree(&mut settings_vcx)).unwrap()["aria"]["label"],
        "Sources"
    );
    press_key(&mut settings_vcx, "enter");
    draw(&mut settings_vcx);

    let sources_tree = a11y_tree(&mut settings_vcx);
    let sources_region =
        find_node_by_element_id(&sources_tree, "sources-scroll").expect("sources region");
    assert_eq!(sources_region["aria"]["role"], "Region");
    assert_eq!(sources_region["aria"]["label"], "Sources");
    assert_eq!(
        find_node_by_element_id(&sources_tree, "sources-empty").unwrap()["aria"]["value"],
        "No sources yet."
    );

    let add_btn = tab_until(&mut settings_vcx, "source-add", false);
    assert_eq!(add_btn["aria"]["role"], "Button");
    press_key(&mut settings_vcx, "enter");
    draw(&mut settings_vcx);

    let editor_tree = a11y_tree(&mut settings_vcx);
    let editor_head =
        find_node_by_element_id(&editor_tree, "source-editor-heading").expect("editor heading");
    assert_eq!(editor_head["aria"]["role"], "Heading");
    assert_eq!(editor_head["aria"]["level"], 2);
    assert_eq!(editor_head["aria"]["label"], "Add a Source");
    assert_eq!(
        focused_node(&editor_tree).unwrap()["aria"]["label"],
        "Source name"
    );

    press_key(&mut settings_vcx, "tab");
    assert_eq!(
        focused_node(&a11y_tree(&mut settings_vcx)).unwrap()["aria"]["label"],
        "Server address"
    );
    settings_vcx.simulate_input("http://example.invalid:7485");
    draw(&mut settings_vcx);
    let http_warn_tree = a11y_tree(&mut settings_vcx);
    let http_warn = find_node_by_element_id(&http_warn_tree, "source-plain-http-warning")
        .expect("plain HTTP warning");
    assert_eq!(http_warn["aria"]["role"], "Status");
    assert!(
        http_warn["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("plain HTTP")
    );

    let submit_src = tab_until(&mut settings_vcx, "source-submit", false);
    assert_eq!(submit_src["aria"]["role"], "Button");
    press_key(&mut settings_vcx, "enter");
    draw(&mut settings_vcx);
    let err_tree = a11y_tree(&mut settings_vcx);
    let src_err =
        find_node_by_element_id(&err_tree, "source-editor-error").expect("source editor error");
    assert_eq!(src_err["aria"]["role"], "Status");
    assert_eq!(src_err["aria"]["value"], "Give the source a name.");

    press_key(&mut settings_vcx, "escape");
    draw(&mut settings_vcx);
    assert_eq!(
        focused_node(&a11y_tree(&mut settings_vcx)).and_then(element_name),
        Some("source-add"),
        "Escape from SourceEditor must restore focus to Add Source button"
    );
}

#[gpui::test]
fn sources_view_row_labels_and_confirmation_accessibility(cx: &mut TestAppContext) {
    cx.update(gpui_component::init);
    let data = cx.new(|_| cadet_desktop::shortcuts::SettingsData {
        theme_mode: cadet_desktop::prefs::ThemeMode::System,
        persistence_notice: None,
        global_error: None,
        list: None,
        sources: Some(cadet_desktop::views::sources::SourceList {
            states: vec![cadet_desktop::state::SourceState {
                source: cadet_desktop::remote::SourceSnapshot {
                    name: "studio".into(),
                    config: Ok(cadet_registry::CadetSource::cadet(
                        "https://studio.example:7485",
                    )),
                    provider_label: None,
                    account_id: None,
                    completeness: cadet_sources::ListingCompleteness::Complete,
                    capabilities: cadet_core::SourceCapabilities::full(),
                    synced_ms: Some(1_700_000_000_000),
                    server_version: Some("0.9.1".into()),
                    hidden: vec!["local-dup".into()],
                    warnings: vec!["One remote warning".into()],
                },
                problem: None,
                warnings: vec!["One remote warning".into()],
                asking: false,
                asked_at: None,
                ask_again: false,
            }],
            error: None,
            project_counts: [("studio".to_string(), 2usize)].into_iter().collect(),
            source_projects: [(
                "studio".to_string(),
                vec![
                    cadet_desktop::views::sources::SourceProjectInfo {
                        name: "work".into(),
                        storage: Some(cadet_sources::StorageKind::Markdown),
                        access: cadet_sources::ProjectAccess::Listed,
                    },
                    cadet_desktop::views::sources::SourceProjectInfo {
                        name: "archive".into(),
                        storage: Some(cadet_sources::StorageKind::Sqlite),
                        access: cadet_sources::ProjectAccess::Unlisted,
                    },
                ],
            )]
            .into_iter()
            .collect(),
        }),
    });
    let actions = cadet_desktop::views::sources::SourceActions {
        save: Rc::new(|_, _| None),
        remove: Rc::new(|_, _| false),
        refresh: Rc::new(|_, _| {}),
    };
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| cadet_desktop::views::sources::SourcesView::new(data, actions, cx));
        Root::new(view, window, cx)
    });
    let mut vcx = VisualTestContext::from_window(window.into(), cx);
    vcx.simulate_accessibility_activation();
    draw(&mut vcx);

    let tree = a11y_tree(&mut vcx);
    let list = find_node_by_element_id(&tree, "sources-list").expect("sources list");
    assert_eq!(list["aria"]["role"], "List");
    let row = find_node_by_element_id(&tree, "source-row-0-studio").expect("source row");
    assert_eq!(row["aria"]["role"], "ListItem");
    let heading = find_node_by_element_id(&tree, "source-name-0-studio").expect("source heading");
    assert_eq!(heading["aria"]["role"], "Heading");
    assert_eq!(heading["aria"]["level"], 3);
    assert_eq!(heading["aria"]["label"], "studio");
    let meta = find_node_by_element_id(&tree, "source-meta-0-studio").expect("source meta");
    assert_eq!(meta["aria"]["role"], "Label");
    assert!(
        meta["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("https://studio.example:7485 · version 0.9.1 · 2 projects")
    );
    let md_badge =
        find_node_by_element_id(&tree, "source-project-0-0-studio").expect("markdown badge");
    assert_eq!(md_badge["aria"]["role"], "Label");
    assert_eq!(md_badge["aria"]["value"], "work · Markdown");
    let db_badge =
        find_node_by_element_id(&tree, "source-project-0-1-studio").expect("sqlite badge");
    assert_eq!(db_badge["aria"]["role"], "Label");
    assert_eq!(db_badge["aria"]["value"], "archive · SQLite · not listed");
    assert_eq!(
        find_node_by_element_id(&tree, "source-warning-0-0-studio").unwrap()["aria"]["value"],
        "One remote warning"
    );
    assert!(
        find_node_by_element_id(&tree, "source-hidden-0-studio").unwrap()["aria"]["value"]
            .as_str()
            .unwrap()
            .contains("local-dup")
    );
    assert_eq!(
        find_node_by_element_id(&tree, "source-refresh-studio").unwrap()["aria"]["label"],
        "Refresh studio"
    );
    assert_eq!(
        find_node_by_element_id(&tree, "source-edit-studio").unwrap()["aria"]["label"],
        "Edit studio"
    );
    let rm_btn = tab_until(&mut vcx, "source-remove-studio", false);
    assert_eq!(rm_btn["aria"]["label"], "Remove studio");
    press_key(&mut vcx, "enter");
    draw(&mut vcx);

    let confirm_tree = a11y_tree(&mut vcx);
    let msg =
        find_node_by_element_id(&confirm_tree, "source-confirm-msg-0-studio").expect("confirm msg");
    assert_eq!(msg["aria"]["role"], "Status");
    assert_eq!(
        focused_node(&confirm_tree).and_then(element_name),
        Some("source-keep-studio")
    );
    assert_eq!(
        find_node_by_element_id(&confirm_tree, "source-keep-studio").unwrap()["aria"]["label"],
        "Keep studio"
    );
    assert_eq!(
        find_node_by_element_id(&confirm_tree, "source-confirm-studio").unwrap()["aria"]["label"],
        "Confirm remove studio"
    );
}

#[gpui::test]
fn hold_reason_dialog_chained_from_state_picker_accessibility_and_focus_restoration(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let md_dir = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&md_dir).unwrap();
    std::fs::write(
        md_dir.join("project.toml"),
        r#"[project]
id = "work"
name = "Work Synthetic"
prefix = "WRK"

[tasks]
match = "frontmatter"

[workflow]
states = ["todo", "doing", "blocked", "done"]
initial = "todo"
terminal = ["done"]

[rules]
require_hold_reason = true

[[fields]]
name = "hold_reason"
type = "str"
"#,
    )
    .unwrap();
    let mut reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(cadet_registry::Project {
        id: "work".into(),
        backend: cadet_registry::BackendKind::Markdown,
        path: Some(md_dir),
        place: None,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.set_default("work").unwrap();
    reg.save().unwrap();
    let svc = CadetService::new(home.clone());
    let created = svc
        .create_task(
            "work",
            CreateDraft {
                title: "Blocked task candidate".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap()
        .created;

    let (view, mut vcx) = open_window(home, cx);

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(created.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });
    draw(&mut vcx);

    let state_btn = tab_until(&mut vcx, "detail-prop-state", false);
    assert_eq!(state_btn["aria"]["role"], "Button");
    press_key(&mut vcx, "enter");
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    press_key(&mut vcx, "down");
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "enter");
    let deadline = Instant::now() + Duration::from_secs(5);
    while find_node_by_element_id(&a11y_tree(&mut vcx), "hold-reason-dialog").is_none() {
        assert!(Instant::now() < deadline, "hold-reason dialog did not open");
        draw(&mut vcx);
        std::thread::sleep(Duration::from_millis(5));
    }

    let dialog_tree = a11y_tree(&mut vcx);
    let group =
        find_node_by_element_id(&dialog_tree, "hold-reason-dialog").expect("hold reason group");
    assert_eq!(group["aria"]["role"], "Group");
    assert_eq!(group["aria"]["label"], "Why is this task blocked?");
    assert_eq!(
        focused_node(&dialog_tree).unwrap()["aria"]["label"],
        "Reason for blocking this task",
        "hold-reason dialog must focus the reason input initially"
    );

    let save_btn = tab_until(&mut vcx, "hold-reason-save", false);
    assert_eq!(save_btn["aria"]["role"], "Button");
    assert_eq!(save_btn["aria"]["label"], "Move to blocked");
    press_key(&mut vcx, "enter");
    draw(&mut vcx);

    let err_tree = a11y_tree(&mut vcx);
    let err_node = find_node_by_element_id(&err_tree, "hold-reason-error")
        .expect("empty hold-reason submit must show accessible alert");
    assert_eq!(err_node["aria"]["role"], "Status");
    assert_eq!(
        err_node["aria"]["value"],
        "Enter a reason for blocking this task."
    );
    assert_eq!(
        focused_node(&err_tree).unwrap()["aria"]["label"],
        "Reason for blocking this task",
        "empty hold-reason submit must return focus to the input"
    );

    press_key(&mut vcx, "escape");
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-prop-state"),
        "cancelling chained hold-reason dialog must restore focus to detail-prop-state"
    );

    press_key(&mut vcx, "enter");
    draw(&mut vcx);
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "down");
    press_key(&mut vcx, "enter");
    let deadline = Instant::now() + Duration::from_secs(5);
    while find_node_by_element_id(&a11y_tree(&mut vcx), "hold-reason-dialog").is_none() {
        assert!(
            Instant::now() < deadline,
            "hold-reason dialog did not reopen"
        );
        draw(&mut vcx);
        std::thread::sleep(Duration::from_millis(5));
    }

    vcx.simulate_input("Waiting on upstream approval");
    press_key(&mut vcx, "enter");
    wait_for(&mut vcx, &view, |w| {
        w.active_requests() == 0
            && w.model()
                .detail_row(&created)
                .is_some_and(|r| r.summary.state == "blocked")
    });
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-prop-state"),
        "submitting hold-reason dialog via Enter must restore focus to detail-prop-state"
    );
    let saved = svc.load_task_detail("work", &created.uid).unwrap().task;
    assert_eq!(saved.state, "blocked");
    assert_eq!(
        saved.fields.get("hold_reason"),
        Some(&cadet_core::FieldValue::Str(
            "Waiting on upstream approval".into()
        ))
    );
}

#[gpui::test]
fn terminal_state_picker_accessibility_traversal_and_unnumbered_labels(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let md_dir = root.join("multi");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&md_dir).unwrap();
    std::fs::write(
        md_dir.join("project.toml"),
        r#"[project]
id = "multi"
name = "Multi Synthetic"
prefix = "MUL"

[tasks]
match = "frontmatter"

[workflow]
states = ["open", "shipped", "wontfix"]
initial = "open"
terminal = ["shipped", "wontfix"]
"#,
    )
    .unwrap();
    let mut reg = cadet_registry::Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(cadet_registry::Project {
        id: "multi".into(),
        backend: cadet_registry::BackendKind::Markdown,
        path: Some(md_dir),
        place: None,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.set_default("multi").unwrap();
    reg.save().unwrap();
    let svc = CadetService::new(home.clone());
    let created = svc
        .create_task(
            "multi",
            CreateDraft {
                title: "Multi-terminal synthetic task".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap()
        .created;

    let (view, mut vcx) = open_window(home, cx);
    let status_id = format!("task-status-multi-{}", created.uid);
    let status_btn = tab_until(&mut vcx, &status_id, false);
    assert_eq!(status_btn["aria"]["role"], "Button");
    press_key(&mut vcx, "enter");

    let deadline = Instant::now() + Duration::from_secs(5);
    while find_node_by_element_id(&a11y_tree(&mut vcx), "terminal-state-picker").is_none() {
        assert!(
            Instant::now() < deadline,
            "terminal state picker did not open"
        );
        draw(&mut vcx);
        std::thread::sleep(Duration::from_millis(5));
    }

    let picker_tree = a11y_tree(&mut vcx);
    let dialog = picker_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "Dialog")
        .expect("terminal picker dialog");
    assert_eq!(dialog["aria"]["label"], "Complete · MUL-1");
    let group = find_node_by_element_id(&picker_tree, "terminal-state-picker")
        .expect("terminal picker group");
    assert_eq!(group["aria"]["role"], "Group");
    assert_eq!(group["aria"]["label"], "Complete MUL-1");
    let prompt = find_node_by_element_id(&picker_tree, "terminal-picker-prompt")
        .expect("terminal picker prompt");
    assert_eq!(prompt["aria"]["role"], "Label");
    assert_eq!(
        prompt["aria"]["value"],
        "Choose a terminal state for MUL-1."
    );
    assert_eq!(
        focused_node(&picker_tree).and_then(element_name),
        Some("terminal-opt-shipped")
    );
    assert_eq!(
        focused_node(&picker_tree).unwrap()["aria"]["role"],
        "Button"
    );
    assert_eq!(
        focused_node(&picker_tree).unwrap()["aria"]["label"],
        "Complete MUL-1 as shipped"
    );

    press_key(&mut vcx, "tab");
    draw(&mut vcx);
    let opt2_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&opt2_tree).and_then(element_name),
        Some("terminal-opt-wontfix")
    );
    assert_eq!(
        focused_node(&opt2_tree).unwrap()["aria"]["label"],
        "Complete MUL-1 as wontfix"
    );

    press_key(&mut vcx, "tab");
    draw(&mut vcx);
    let cancel_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&cancel_tree).and_then(element_name),
        Some("terminal-picker-cancel")
    );
    assert_eq!(
        focused_node(&cancel_tree).unwrap()["aria"]["role"],
        "Button"
    );
    assert_eq!(
        focused_node(&cancel_tree).unwrap()["aria"]["label"],
        "Cancel completion"
    );

    press_key(&mut vcx, "escape");
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some(status_id.as_str()),
        "Escape from terminal picker must restore focus to triggering status button"
    );

    vcx.update(|window, cx| {
        let (registry, palette) = {
            let w = view.read(cx);
            (w.shortcuts().registry.clone(), w.palette())
        };
        cadet_desktop::views::triage::open_terminal_state_picker(
            cadet_desktop::views::triage::TriageContext { registry, palette },
            cadet_desktop::service::ChooseTerminalQuestion {
                task: cadet_desktop::service::TaskRef {
                    project_id: "multi".into(),
                    uid: "temp-uid".into(),
                    key: cadet_core::TaskKey::new("WRK", 0),
                },
                current_state: "open".into(),
                states: vec!["shipped".into(), "wontfix".into()],
            },
            |_, _, _| {},
            window,
            cx,
        );
    });
    draw(&mut vcx);

    let unnumbered_tree = a11y_tree(&mut vcx);
    let unnumbered_dialog = unnumbered_tree["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|n| n["aria"]["role"] == "Dialog")
        .expect("unnumbered terminal picker dialog");
    assert_eq!(unnumbered_dialog["aria"]["label"], "Complete task");
    assert_eq!(
        find_node_by_element_id(&unnumbered_tree, "terminal-state-picker").unwrap()["aria"]["label"],
        "Complete this task"
    );
    assert_eq!(
        find_node_by_element_id(&unnumbered_tree, "terminal-picker-prompt").unwrap()["aria"]["value"],
        "Choose a terminal state for this task."
    );
    assert_eq!(
        find_node_by_element_id(&unnumbered_tree, "terminal-opt-shipped").unwrap()["aria"]["label"],
        "Complete this task as shipped"
    );

    press_key(&mut vcx, "escape");
    draw(&mut vcx);
    assert!(!vcx.update(|window, cx| window.has_active_dialog(cx)));
}

#[gpui::test]
fn sync_conflict_comparison_keyboard_a11y_disabled_retry_and_stale_guards(cx: &mut TestAppContext) {
    use crate::support::desk::{Desk, WORK};
    use crate::support::{CachedTaskReadFault, Machines};
    use cadet_app::{
        TaskChanges,
        outbox::{Outbox, ProblemResolution},
    };
    use cadet_desktop::service::TaskQueue;

    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    desk.cx.simulate_accessibility_activation();
    desk.wait("remote queue support", |w| {
        w.model()
            .project_snapshot(WORK)
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| matches!(r.queue, TaskQueue::Ready(_)))
    });

    let server = CadetService::new(machines.studio());
    let title = "Synthetic sync a11y conflict";
    server
        .create_task(
            "work",
            CreateDraft {
                title: title.into(),
                body: "Base sync body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let task = desk.wait_task(WORK, title);

    let shared_prefix = "Shared sync context line for long conflict comparison.\n".repeat(12);
    assert!(shared_prefix.len() > 500);
    let server_body = format!("{shared_prefix}Server version\n  Must be reviewed first beta");
    let mine_body = format!("{shared_prefix}Client version\n  Stays copyable on error alpha");
    server
        .change_task(
            "work",
            &task.uid,
            TaskChanges {
                body: Some(server_body.clone()),
                ..Default::default()
            },
            &Default::default(),
            today(),
        )
        .unwrap();
    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                body: Some(mine_body.clone()),
                ..Default::default()
            },
            cx,
        );
    });

    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("remote conflict problem", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
    });
    let issue = queue.problems().unwrap().remove(0);
    let scope = format!("sync-conflict-{}", issue.id.as_str());
    let cmp_id = format!("{scope}-comparison");
    let mine_heading_id = format!("{scope}-heading-mine");
    let other_heading_id = format!("{scope}-heading-other");
    let mine_cell_id = format!("{scope}-field-0-mine");
    let other_cell_id = format!("{scope}-field-0-other");
    let other_status_id = format!("{scope}-other-status");
    let copy_mine_id = format!("{scope}-copy-mine");
    let copy_other_id = format!("{scope}-copy-other");
    let retry_load_id = format!("{scope}-retry-load");
    let retry_id = format!("sync-retry-{}", issue.id.as_str());
    let drop_id = format!("sync-drop-{}", issue.id.as_str());

    fn wait_a11y_pred(
        vcx: &mut VisualTestContext,
        what: &str,
        pred: impl Fn(&Value) -> bool,
    ) -> Value {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let tree = a11y_tree(vcx);
            if pred(&tree) {
                return tree;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    let _ = tab_until(&mut desk.cx, "titlebar-sync-status", false);
    press_key(&mut desk.cx, "enter");
    let _ = wait_a11y_pred(&mut desk.cx, "initial sync comparison", |tree| {
        find_node_by_element_id(tree, &other_cell_id).is_some()
    });

    let read_fault = CachedTaskReadFault::inject(&machines.mac(), WORK, &task.uid);
    let err_tree = wait_a11y_pred(&mut desk.cx, "errored sync comparison", |tree| {
        find_node_by_element_id(tree, &other_status_id).is_some_and(|node| {
            node["aria"]["value"]
                .as_str()
                .unwrap_or("")
                .contains("Could not read the server’s version")
        })
    });
    let cmp = find_node_by_element_id(&err_tree, &cmp_id).expect("sync comparison region");
    assert_eq!(cmp["aria"]["role"], "Region");
    assert_eq!(cmp["aria"]["label"], "Version comparison");
    let mine_head = find_node_by_element_id(&err_tree, &mine_heading_id).expect("mine heading");
    assert_eq!(mine_head["aria"]["role"], "Heading");
    assert_eq!(mine_head["aria"]["level"], 4);
    assert_eq!(mine_head["aria"]["label"], "Yours");
    let other_head = find_node_by_element_id(&err_tree, &other_heading_id).expect("other heading");
    assert_eq!(other_head["aria"]["role"], "Heading");
    assert_eq!(other_head["aria"]["level"], 4);
    assert_eq!(other_head["aria"]["label"], "Server");
    let status = find_node_by_element_id(&err_tree, &other_status_id).expect("error status");
    assert_eq!(status["aria"]["role"], "Status");
    assert!(
        status["aria"]["value"]
            .as_str()
            .unwrap_or("")
            .contains("Could not read the server’s version")
    );

    let copy_mine = find_node_by_element_id(&err_tree, &copy_mine_id).expect("copy mine");
    assert_eq!(copy_mine["aria"]["role"], "Button");
    assert_eq!(copy_mine["aria"]["label"], "Copy your version");
    assert!(node_is_actionable(copy_mine));

    let copy_other = find_node_by_element_id(&err_tree, &copy_other_id).expect("copy other");
    assert_eq!(copy_other["aria"]["role"], "Button");
    assert_eq!(copy_other["aria"]["label"], "Copy server version");
    assert!(
        !node_is_actionable(copy_other),
        "Copy server must be disabled while server value failed to load"
    );

    let drop_disabled = find_node_by_element_id(&err_tree, &drop_id).expect("disabled drop");
    assert_eq!(drop_disabled["aria"]["role"], "Button");
    assert!(
        drop_disabled["aria"]["label"]
            .as_str()
            .unwrap_or("")
            .starts_with("Keep the server’s for ")
    );
    assert!(
        !node_is_actionable(drop_disabled),
        "Keep the server’s must be disabled while server value failed to load"
    );
    assert!(find_node_by_element_id(&err_tree, &retry_id).is_none());

    let retry_load = find_node_by_element_id(&err_tree, &retry_load_id).expect("retry load");
    assert_eq!(retry_load["aria"]["role"], "Button");
    assert!(
        retry_load["aria"]["label"]
            .as_str()
            .unwrap_or("")
            .starts_with("Retry loading server version for ")
    );
    assert!(node_is_actionable(retry_load));

    let stops = tab_collect_stops(&mut desk.cx, false, 25);
    assert!(
        !stops.iter().any(|id| id == &copy_other_id),
        "Tab must skip disabled sync copy-other"
    );
    assert!(
        !stops.iter().any(|id| id == &drop_id),
        "Tab must skip disabled sync drop"
    );
    assert!(stops.iter().any(|id| id == &copy_mine_id));
    assert!(stops.iter().any(|id| id == &retry_load_id));

    let _ = tab_until(&mut desk.cx, &copy_mine_id, false);
    desk.cx.write_to_clipboard(gpui::ClipboardItem::new_string(
        "sentinel-sync-enter".into(),
    ));
    press_key(&mut desk.cx, "enter");
    assert_eq!(
        desk.cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(mine_body.as_str()),
        "Enter on sync Copy yours must copy verbatim local text"
    );
    assert!(!desk.cx.update(|window, cx| window.has_active_dialog(cx)));

    let _ = tab_until(&mut desk.cx, &retry_load_id, false);
    read_fault.restore();
    press_key(&mut desk.cx, "space");
    assert!(
        a11y_tree(&mut desk.cx)["gpui_focus"].as_str().is_some(),
        "focus must remain valid when sync Retry load is activated"
    );
    let avail_tree = wait_a11y_pred(&mut desk.cx, "recovered sync comparison", |tree| {
        find_node_by_element_id(tree, &other_cell_id).is_some()
            && find_node_by_element_id(tree, &retry_load_id).is_none()
    });
    assert!(
        avail_tree["gpui_focus"].as_str().is_some(),
        "focus must remain valid after sync Retry load unmounts"
    );
    assert!(find_node_by_element_id(&avail_tree, &retry_load_id).is_none());
    let mine_cell = find_node_by_element_id(&avail_tree, &mine_cell_id).expect("mine cell");
    assert_eq!(mine_cell["aria"]["role"], "Label");
    assert_eq!(
        mine_cell["aria"]["value"].as_str(),
        Some(format!("Yours, Description: {mine_body}").as_str()),
        "sync mine AccessKit value must expose complete differing suffix beyond 500 chars"
    );
    let server_cell = find_node_by_element_id(&avail_tree, &other_cell_id).expect("server cell");
    assert_eq!(server_cell["aria"]["role"], "Label");
    assert_eq!(
        server_cell["aria"]["value"].as_str(),
        Some(format!("Server, Description: {server_body}").as_str()),
        "sync server AccessKit value must expose complete differing suffix beyond 500 chars"
    );
    for enabled_id in [&copy_mine_id, &copy_other_id, &retry_id, &drop_id] {
        let node = find_node_by_element_id(&avail_tree, enabled_id).expect(enabled_id);
        assert!(
            node_is_actionable(node),
            "{enabled_id} must be actionable once server comparison loads"
        );
    }

    let _ = tab_until(&mut desk.cx, &copy_other_id, false);
    desk.cx.write_to_clipboard(gpui::ClipboardItem::new_string(
        "sentinel-sync-space".into(),
    ));
    press_key(&mut desk.cx, "space");
    assert_eq!(
        desk.cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(server_body.as_str()),
        "Space on sync Copy server must copy verbatim server text"
    );
    assert!(!desk.cx.update(|window, cx| window.has_active_dialog(cx)));

    let _ = tab_until(&mut desk.cx, &drop_id, false);
    press_key(&mut desk.cx, "enter");
    assert!(desk.cx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(
        focused_node(&a11y_tree(&mut desk.cx)).and_then(element_name),
        Some("sync-cancel-drop")
    );

    server.delete_task("work", &task.uid, today()).unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let _ = wait_a11y_pred(
        &mut desk.cx,
        "server value gone while drop dialog open",
        |tree| {
            find_node_by_element_id(tree, &other_status_id).is_some_and(|node| {
                node["aria"]["value"]
                    .as_str()
                    .unwrap_or("")
                    .contains("no longer available")
            })
        },
    );

    let _ = tab_until(&mut desk.cx, "sync-confirm-drop", false);
    press_key(&mut desk.cx, "enter");
    assert!(!desk.cx.update(|window, cx| window.has_active_dialog(cx)));
    assert_eq!(queue.problems().unwrap().len(), 1);
    assert!(
        desk.toast().contains("server version changed"),
        "expected stale drop refusal toast, got: {}",
        desk.toast()
    );
    let after_stale = a11y_tree(&mut desk.cx);
    assert_eq!(
        focused_node(&after_stale).and_then(element_name),
        Some(drop_id.as_str()),
        "stale drop refusal must restore keyboard focus to sync-drop trigger"
    );
    let updated_drop = find_node_by_element_id(&after_stale, &drop_id).expect("updated drop");
    assert!(
        updated_drop["aria"]["label"]
            .as_str()
            .unwrap_or("")
            .starts_with("Drop for ")
    );
    let _ = tab_until(&mut desk.cx, &copy_mine_id, true);
}

fn open_sized_window(
    home: PathBuf,
    window_size: gpui::Size<gpui::Pixels>,
    cx: &mut TestAppContext,
) -> (Entity<CadetWindow>, VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let config = DesktopConfig {
        cadet_home: home,
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let mut slot = None;
    let window = cx.open_window(window_size, |window, cx| {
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

fn resize_window(vcx: &mut VisualTestContext, size: gpui::Size<gpui::Pixels>) {
    vcx.update(|window, cx| {
        window.resize(size);
        window.bounds_changed(cx);
        let _ = window.draw(cx);
        assert_eq!(window.viewport_size(), size);
    });
    draw(vcx);
}

fn bounds_of(vcx: &mut VisualTestContext, id: &str) -> gpui::Bounds<gpui::Pixels> {
    draw(vcx);
    vcx.debug_bounds(crate::support::desk::intern_selector(id))
        .unwrap_or_else(|| panic!("expected bounds for `{id}`"))
}

fn assert_no_overlap(
    a_id: &str,
    a: gpui::Bounds<gpui::Pixels>,
    b_id: &str,
    b: gpui::Bounds<gpui::Pixels>,
) {
    let x_overlap = a.left() < b.right() && b.left() < a.right();
    let y_overlap = a.top() < b.bottom() && b.top() < a.bottom();
    assert!(
        !(x_overlap && y_overlap),
        "`{a_id}` ({a:?}) overlaps `{b_id}` ({b:?})"
    );
}

#[gpui::test]
fn detail_narrow_window_stacks_toolbar_and_editor_without_overlap_and_preserves_tab_order(
    cx: &mut TestAppContext,
) {
    let (_dir, home) = seed_workspace();
    let svc = CadetService::new(home.clone());
    let first_uid = svc
        .load_project("alpha", today())
        .unwrap()
        .tasks
        .into_iter()
        .find(|t| t.summary.key.to_string() == "ALP-1")
        .unwrap()
        .summary
        .uid;
    svc.change_task(
        "alpha",
        &first_uid,
        cadet_app::TaskChanges {
            body: Some(
                "Prepare checklist\nConfirm staging backup\nVerify checksums\nNotify channel"
                    .into(),
            ),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();

    let viewport = gpui::size(px(640.), px(480.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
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

    let toolbar = bounds_of(&mut vcx, "detail-breadcrumb");
    let back = bounds_of(&mut vcx, "detail-back-btn");
    let proj = bounds_of(&mut vcx, "detail-project-label");
    let copy_key = bounds_of(&mut vcx, "detail-copy-key-btn");
    let undo_btn = bounds_of(&mut vcx, "detail-undo-project-btn");
    let open_editor = bounds_of(&mut vcx, "detail-open-editor-btn");
    let delete_btn = bounds_of(&mut vcx, "detail-delete-btn");

    for (id, rect) in [
        ("detail-back-btn", back),
        ("detail-project-label", proj),
        ("detail-copy-key-btn", copy_key),
        ("detail-undo-project-btn", undo_btn),
        ("detail-open-editor-btn", open_editor),
        ("detail-delete-btn", delete_btn),
    ] {
        assert!(
            rect.left() >= toolbar.left()
                && rect.right() <= toolbar.right()
                && rect.right() <= viewport.width
                && rect.top() >= toolbar.top()
                && rect.bottom() <= toolbar.bottom(),
            "`{id}` ({rect:?}) exceeded toolbar ({toolbar:?}) or viewport ({viewport:?})"
        );
    }

    for (lid, lrect) in [
        ("detail-back-btn", back),
        ("detail-project-label", proj),
        ("detail-copy-key-btn", copy_key),
    ] {
        for (rid, rrect) in [
            ("detail-undo-project-btn", undo_btn),
            ("detail-open-editor-btn", open_editor),
            ("detail-delete-btn", delete_btn),
        ] {
            assert_no_overlap(lid, lrect, rid, rrect);
        }
    }

    let body = bounds_of(&mut vcx, "detail-body");
    let main_col = bounds_of(&mut vcx, "detail-main-scroll");
    let sidebar = bounds_of(&mut vcx, "detail-sidebar-scroll");
    let title_wrap = bounds_of(&mut vcx, "detail-title-wrapper");
    let preview_btn = bounds_of(&mut vcx, "detail-body-preview-btn");
    let edit_btn = bounds_of(&mut vcx, "detail-body-edit-btn");

    assert!(
        sidebar.top() >= main_col.bottom() - px(1.),
        "Properties sidebar ({sidebar:?}) must stack below main column ({main_col:?}) at 640x480"
    );
    assert!(
        title_wrap.size.width >= px(300.),
        "title input must stay readable at 640x480, got {title_wrap:?}"
    );
    assert!(
        preview_btn.right() <= body.right() && edit_btn.right() <= body.right(),
        "Preview/Edit controls must fit inside body ({body:?}); preview={preview_btn:?} edit={edit_btn:?}"
    );

    let _ = tab_until(&mut vcx, "detail-back-btn", false);
    let _ = tab_until(&mut vcx, "detail-copy-key-btn", false);
    let _ = tab_until(&mut vcx, "detail-undo-project-btn", false);
    let _ = tab_until(&mut vcx, "detail-open-editor-btn", false);
    let _ = tab_until(&mut vcx, "detail-delete-btn", false);
    let _ = tab_until(&mut vcx, "detail-body-preview-btn", false);
    let _ = tab_until(&mut vcx, "detail-body-edit-btn", false);
    let prop_state = tab_until(&mut vcx, "detail-prop-state", false);
    assert_eq!(prop_state["aria"]["label"], "State: todo");
    let state_rect = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        state_rect.top() >= body.top() && state_rect.bottom() <= body.bottom(),
        "focused State property ({state_rect:?}) must be scrolled into view inside body ({body:?})"
    );

    let _ = tab_until(&mut vcx, "detail-body-edit-btn", true);
    let edit_rect = bounds_of(&mut vcx, "detail-body-edit-btn");
    assert!(
        edit_rect.top() >= body.top() && edit_rect.bottom() <= body.bottom(),
        "Shift-Tab back to Edit ({edit_rect:?}) must stay visible inside body ({body:?})"
    );

    let _ = tab_until(&mut vcx, "detail-prop-state", false);
    resize_window(&mut vcx, gpui::size(px(1080.), px(720.)));
    let wide_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&wide_tree).and_then(element_name),
        Some("detail-prop-state"),
        "focus must remain on detail-prop-state when resizing wider across breakpoint"
    );
    let wide_sidebar = bounds_of(&mut vcx, "detail-sidebar-scroll");
    let wide_state = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        wide_state.top() >= wide_sidebar.top() && wide_state.bottom() <= wide_sidebar.bottom(),
        "focused detail-prop-state ({wide_state:?}) must remain visible inside wide sidebar ({wide_sidebar:?})"
    );
    resize_window(&mut vcx, gpui::size(px(640.), px(480.)));
    let narrow_tree = a11y_tree(&mut vcx);
    assert_eq!(
        focused_node(&narrow_tree).and_then(element_name),
        Some("detail-prop-state"),
        "focus must remain on detail-prop-state when resizing narrower across breakpoint"
    );
    let narrow_body = bounds_of(&mut vcx, "detail-body");
    let narrow_state = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        narrow_state.top() >= narrow_body.top() && narrow_state.bottom() <= narrow_body.bottom(),
        "focused detail-prop-state ({narrow_state:?}) must remain visible inside narrow body ({narrow_body:?})"
    );
}

#[gpui::test]
fn detail_normal_window_keeps_side_by_side_layout(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let viewport = gpui::size(px(1080.), px(720.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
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

    let back = bounds_of(&mut vcx, "detail-back-btn");
    let proj = bounds_of(&mut vcx, "detail-project-label");
    let copy_key = bounds_of(&mut vcx, "detail-copy-key-btn");
    let delete_btn = bounds_of(&mut vcx, "detail-delete-btn");
    assert_no_overlap("detail-back-btn", back, "detail-delete-btn", delete_btn);
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-delete-btn",
        delete_btn,
    );
    assert_no_overlap(
        "detail-copy-key-btn",
        copy_key,
        "detail-delete-btn",
        delete_btn,
    );

    let main_col = bounds_of(&mut vcx, "detail-main-scroll");
    let sidebar = bounds_of(&mut vcx, "detail-sidebar-scroll");
    assert!(
        sidebar.left() >= main_col.right() - px(1.),
        "normal window must keep Properties ({sidebar:?}) beside main column ({main_col:?})"
    );
}

#[gpui::test]
fn detail_narrow_tab_scrolls_offscreen_properties_and_back_into_view(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let svc = CadetService::new(home.clone());
    let first_uid = svc
        .load_project("alpha", today())
        .unwrap()
        .tasks
        .into_iter()
        .find(|t| t.summary.key.to_string() == "ALP-1")
        .unwrap()
        .summary
        .uid;
    let long_body = (1..=18)
        .map(|i| format!("Line {i}: synthetic task description line for scroll testing."))
        .collect::<Vec<_>>()
        .join("\n\n");
    svc.change_task(
        "alpha",
        &first_uid,
        cadet_app::TaskChanges {
            body: Some(long_body),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();

    let viewport = gpui::size(px(640.), px(480.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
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

    let body = bounds_of(&mut vcx, "detail-body");
    let state_before = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        state_before.top() >= body.bottom(),
        "precondition: detail-prop-state ({state_before:?}) must start below detail-body ({body:?})"
    );

    let prop_state = tab_until(&mut vcx, "detail-prop-state", false);
    assert_eq!(prop_state["aria"]["label"], "State: todo");
    let state_after = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        state_after.top() >= body.top() && state_after.bottom() <= body.bottom(),
        "Tab to off-screen detail-prop-state ({state_after:?}) must scroll it into view inside body ({body:?})"
    );

    let _ = tab_until(&mut vcx, "detail-body-edit-btn", true);
    let edit_after = bounds_of(&mut vcx, "detail-body-edit-btn");
    assert!(
        edit_after.top() >= body.top() && edit_after.bottom() <= body.bottom(),
        "Shift-Tab back to detail-body-edit-btn ({edit_after:?}) must scroll it into view inside body ({body:?})"
    );

    let _ = tab_until(&mut vcx, "detail-prop-state", false);
    vcx.update(|window, cx| {
        view.read(cx)
            .detail_editor()
            .unwrap()
            .stacked_scroll
            .set_offset(gpui::point(px(0.), px(0.)));
        window.refresh();
        let _ = window.draw(cx);
    });
    draw(&mut vcx);
    let scrolled_away_state = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        scrolled_away_state.top() >= body.bottom(),
        "precondition: after manual scroll to top, detail-prop-state ({scrolled_away_state:?}) is off-screen"
    );
    let _ = tab_until(&mut vcx, "detail-rm-tag-0-a11y", false);
    let tag_rect = bounds_of(&mut vcx, "detail-rm-tag-0-a11y");
    assert!(
        tag_rect.top() >= body.top() && tag_rect.bottom() <= body.bottom(),
        "Tab to detail-rm-tag-0-a11y ({tag_rect:?}) must scroll it into view inside body ({body:?})"
    );
    let _ = tab_until(&mut vcx, "detail-prop-state", true);
    let re_revealed_state = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        re_revealed_state.top() >= body.top() && re_revealed_state.bottom() <= body.bottom(),
        "returning to detail-prop-state from tag remove button ({re_revealed_state:?}) must re-reveal it inside body ({body:?})"
    );

    resize_window(&mut vcx, gpui::size(px(640.), px(260.)));
    let shorter_body = bounds_of(&mut vcx, "detail-body");
    let after_vertical_resize = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        after_vertical_resize.top() >= shorter_body.top()
            && after_vertical_resize.bottom() <= shorter_body.bottom(),
        "vertical shrink must keep focused detail-prop-state ({after_vertical_resize:?}) visible inside body ({shorter_body:?})"
    );
}

#[gpui::test]
fn detail_narrow_collapsed_and_max_sidebar_keep_toolbar_and_editor_unclipped(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("home");
    let proj_dir = root.join("longproj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join("project.toml"),
        r#"[project]
id = "longproj"
name = "Very Long Synthetic Project Name For Narrow Toolbar"
prefix = "LNG"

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
        id: "longproj".into(),
        path: Some(proj_dir),
        place: None,
        backend: cadet_registry::BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: Vec::new(),
    });
    reg.set_default("longproj").unwrap();
    reg.save().unwrap();
    let svc = CadetService::new(home.clone());
    let created = svc
        .create_task(
            "longproj",
            CreateDraft {
                title: "Narrow sidebar check".into(),
                body: "Body text".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    svc.change_task(
        "longproj",
        &created.created.uid,
        cadet_app::TaskChanges {
            priority: Some(Priority::from("high")),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();

    let viewport = gpui::size(px(640.), px(480.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
    let target = view.read_with(&vcx, |w, _| {
        cadet_desktop::state::AppModel::task_ref(
            &w.model().project_snapshot("longproj").unwrap().tasks[0],
        )
    });
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.toggle_sidebar(cx));
        window.refresh();
        let _ = window.draw(cx);
    });
    let toolbar = bounds_of(&mut vcx, "detail-breadcrumb");
    let proj = bounds_of(&mut vcx, "detail-project-label");
    let undo_btn = bounds_of(&mut vcx, "detail-undo-project-btn");
    let delete_btn = bounds_of(&mut vcx, "detail-delete-btn");
    assert!(proj.right() <= toolbar.right());
    assert!(delete_btn.right() <= viewport.width);
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-undo-project-btn",
        undo_btn,
    );
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-delete-btn",
        delete_btn,
    );

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.toggle_sidebar(cx));
        window.refresh();
        let _ = window.draw(cx);
    });
    let _ = tab_until(&mut vcx, "sidebar-resize-handle", false);
    press_key(&mut vcx, "end");
    assert_eq!(view.read_with(&vcx, |w, _| w.sidebar_width()), 280);
    let toolbar = bounds_of(&mut vcx, "detail-breadcrumb");
    let back = bounds_of(&mut vcx, "detail-back-btn");
    let proj = bounds_of(&mut vcx, "detail-project-label");
    let copy_key = bounds_of(&mut vcx, "detail-copy-key-btn");
    let undo_btn = bounds_of(&mut vcx, "detail-undo-project-btn");
    let open_editor = bounds_of(&mut vcx, "detail-open-editor-btn");
    let delete_btn = bounds_of(&mut vcx, "detail-delete-btn");
    for (id, rect) in [
        ("detail-back-btn", back),
        ("detail-project-label", proj),
        ("detail-copy-key-btn", copy_key),
        ("detail-undo-project-btn", undo_btn),
        ("detail-open-editor-btn", open_editor),
        ("detail-delete-btn", delete_btn),
    ] {
        assert!(
            rect.left() >= toolbar.left()
                && rect.right() <= toolbar.right()
                && rect.right() <= viewport.width
                && rect.top() >= toolbar.top()
                && rect.bottom() <= toolbar.bottom(),
            "360px pane: `{id}` ({rect:?}) exceeded toolbar ({toolbar:?})"
        );
    }
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-undo-project-btn",
        undo_btn,
    );
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-open-editor-btn",
        open_editor,
    );
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-delete-btn",
        delete_btn,
    );
    let title_wrap = bounds_of(&mut vcx, "detail-title-wrapper");
    assert!(
        title_wrap.size.width >= px(300.),
        "360px pane must keep title readable, got {title_wrap:?}"
    );
}

#[gpui::test]
fn detail_narrow_conflict_preserves_focus_and_scrolls_between_banner_and_properties(
    cx: &mut TestAppContext,
) {
    let (_dir, home) = seed_workspace();
    let svc = CadetService::new(home.clone());
    let viewport = gpui::size(px(640.), px(480.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
    let target = view.read_with(&vcx, |w, _| {
        let task = w
            .model()
            .project_snapshot("alpha")
            .unwrap()
            .tasks
            .iter()
            .find(|t| t.summary.key.to_string() == "ALP-1")
            .unwrap();
        cadet_desktop::state::AppModel::task_ref(task)
    });
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    vcx.update(|window, cx| {
        view.update(cx, |w, cx| {
            let editor = w.detail_editor_mut().unwrap();
            let title = editor.title_input.clone();
            title.update(cx, |s, cx| s.set_value("Mine", window, cx));
            editor.title_dirty = true;
            cx.notify();
        });
    });
    svc.change_task(
        "alpha",
        &target.uid,
        cadet_app::TaskChanges {
            title: Some("Disk".into()),
            body: Some("Disk body line 1\nDisk body line 2\nDisk body line 3".into()),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();
    vcx.update(|_, cx| {
        view.update(cx, |w, cx| w.request_refresh_project("alpha", cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor()
            .and_then(|e| e.conflict.as_ref())
            .and_then(|c| c.latest_detail.as_ref())
            .is_some()
            && w.active_requests() == 0
    });

    let body = bounds_of(&mut vcx, "detail-body");
    let reload = bounds_of(&mut vcx, "detail-conflict-reload-btn");
    assert!(
        reload.top() >= body.top() && reload.bottom() <= viewport.height,
        "conflict Reload button ({reload:?}) must be visible in 640x480"
    );

    let _ = tab_until(&mut vcx, "detail-conflict-reload-btn", false);
    resize_window(&mut vcx, gpui::size(px(1080.), px(720.)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-conflict-reload-btn")
    );
    resize_window(&mut vcx, gpui::size(px(640.), px(480.)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-conflict-reload-btn")
    );

    let _ = tab_until(&mut vcx, "detail-prop-state", false);
    let body = bounds_of(&mut vcx, "detail-body");
    let state_rect = bounds_of(&mut vcx, "detail-prop-state");
    assert!(
        state_rect.top() >= body.top() && state_rect.bottom() <= body.bottom(),
        "Tab to detail-prop-state ({state_rect:?}) during conflict must scroll it into view inside body ({body:?})"
    );
    let _ = tab_until(&mut vcx, "detail-conflict-reload-btn", true);
    let reload_rect = bounds_of(&mut vcx, "detail-conflict-reload-btn");
    assert!(
        reload_rect.top() >= body.top() && reload_rect.bottom() <= body.bottom(),
        "Shift-Tab back to detail-conflict-reload-btn ({reload_rect:?}) must scroll it into view inside body ({body:?})"
    );

    let _ = tab_until(&mut vcx, "detail-prop-state", false);
    let body = bounds_of(&mut vcx, "detail-body");
    let copy_mine_off = bounds_of(&mut vcx, "detail-conflict-copy-mine");
    let copy_other_off = bounds_of(&mut vcx, "detail-conflict-copy-other");
    assert!(
        copy_mine_off.bottom() <= body.top() && copy_other_off.bottom() <= body.top(),
        "precondition: conflict Copy buttons ({copy_mine_off:?}, {copy_other_off:?}) must scroll above body ({body:?}) while focused on Properties"
    );
    let _ = tab_until(&mut vcx, "detail-conflict-copy-other", true);
    let copy_other_rect = bounds_of(&mut vcx, "detail-conflict-copy-other");
    assert!(
        copy_other_rect.top() >= body.top() && copy_other_rect.bottom() <= body.bottom(),
        "Shift-Tab back to detail-conflict-copy-other ({copy_other_rect:?}) must scroll it into view inside body ({body:?})"
    );
    let _ = tab_until(&mut vcx, "detail-conflict-copy-mine", true);
    let copy_mine_rect = bounds_of(&mut vcx, "detail-conflict-copy-mine");
    assert!(
        copy_mine_rect.top() >= body.top() && copy_mine_rect.bottom() <= body.bottom(),
        "Shift-Tab back to detail-conflict-copy-mine ({copy_mine_rect:?}) must scroll it into view inside body ({body:?})"
    );

    resize_window(&mut vcx, gpui::size(px(1080.), px(720.)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-conflict-copy-mine"),
        "focus must remain on detail-conflict-copy-mine when resizing wider across breakpoint"
    );
    resize_window(&mut vcx, gpui::size(px(640.), px(480.)));
    assert_eq!(
        focused_node(&a11y_tree(&mut vcx)).and_then(element_name),
        Some("detail-conflict-copy-mine"),
        "focus must remain on detail-conflict-copy-mine when resizing narrower across breakpoint"
    );
    let body = bounds_of(&mut vcx, "detail-body");
    let copy_mine_after = bounds_of(&mut vcx, "detail-conflict-copy-mine");
    assert!(
        copy_mine_after.top() >= body.top() && copy_mine_after.bottom() <= body.bottom(),
        "focused detail-conflict-copy-mine ({copy_mine_after:?}) must remain visible inside body ({body:?}) after resize"
    );
}

#[gpui::test]
fn detail_narrow_tab_scrolls_prerequisites_and_subtasks_into_view(cx: &mut TestAppContext) {
    let (_dir, home) = seed_workspace();
    let svc = CadetService::new(home.clone());
    let tasks = svc.load_project("alpha", today()).unwrap().tasks;
    let first_uid = tasks
        .iter()
        .find(|t| t.summary.key.to_string() == "ALP-1")
        .unwrap()
        .summary
        .uid
        .clone();
    let prereq_uid = tasks
        .iter()
        .find(|t| t.summary.key.to_string() == "ALP-2")
        .unwrap()
        .summary
        .uid
        .clone();
    let long_body = (1..=18)
        .map(|i| format!("Line {i}: synthetic task description line for scroll testing."))
        .collect::<Vec<_>>()
        .join("\n\n");
    svc.change_task(
        "alpha",
        &first_uid,
        cadet_app::TaskChanges {
            body: Some(long_body),
            ..Default::default()
        },
        &Default::default(),
        today(),
    )
    .unwrap();
    svc.add_dependency("alpha", &first_uid, &prereq_uid, today())
        .unwrap();
    let child_uid = svc
        .create_task(
            "alpha",
            CreateDraft {
                title: "Synthetic child task".into(),
                parent: Some(cadet_core::TaskUid::parse(&first_uid).unwrap()),
                ..Default::default()
            },
            today(),
        )
        .unwrap()
        .created
        .uid;

    let viewport = gpui::size(px(640.), px(480.));
    let (view, mut vcx) = open_sized_window(home, viewport, cx);
    let target = view
        .read_with(&vcx, |w, _| {
            w.model()
                .project_snapshot("alpha")
                .unwrap()
                .tasks
                .iter()
                .find(|t| t.summary.uid == first_uid)
                .map(cadet_desktop::state::AppModel::task_ref)
        })
        .expect("ALP-1");
    vcx.update(|window, cx| {
        view.update(cx, |w, cx| w.push_detail(target.clone(), window, cx));
    });
    wait_for(&mut vcx, &view, |w| {
        w.detail_editor().is_some() && w.active_requests() == 0
    });

    let prereq_nav = format!("detail-prereq-nav-0-{prereq_uid}");
    let prereq_rm = format!("detail-remove-prereq-0-{prereq_uid}");
    let child_link = format!("detail-link-{child_uid}");
    let child_rm = format!("detail-remove-sub-task-{child_uid}");
    let ids = [
        "detail-add-prereq-btn".to_string(),
        prereq_nav,
        prereq_rm,
        "detail-set-parent".to_string(),
        "detail-add-sub-task".to_string(),
        child_link,
        child_rm,
    ];

    let body = bounds_of(&mut vcx, "detail-body");
    for id in &ids {
        let rect = bounds_of(&mut vcx, id);
        assert!(
            rect.top() >= body.bottom(),
            "precondition: `{id}` ({rect:?}) must start below detail-body ({body:?})"
        );
    }

    for id in &ids {
        let _ = tab_until(&mut vcx, id, false);
        let rect = bounds_of(&mut vcx, id);
        assert!(
            rect.top() >= body.top() && rect.bottom() <= body.bottom(),
            "Tab to `{id}` ({rect:?}) must scroll it into view inside body ({body:?})"
        );
    }
    let _ = tab_until(&mut vcx, "detail-add-prereq-btn", true);
    let back_rect = bounds_of(&mut vcx, "detail-add-prereq-btn");
    assert!(
        back_rect.top() >= body.top() && back_rect.bottom() <= body.bottom(),
        "Shift-Tab back to detail-add-prereq-btn ({back_rect:?}) must scroll it into view inside body ({body:?})"
    );
}

#[gpui::test]
fn detail_narrowest_toolbar_with_remote_waiting_badge_has_no_overlap(cx: &mut TestAppContext) {
    use crate::support::Machines;
    use crate::support::desk::{Desk, WORK};
    use cadet_app::TaskChanges;
    use cadet_desktop::service::TaskQueue;

    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    desk.cx.simulate_accessibility_activation();
    desk.wait("remote queue support", |w| {
        w.model()
            .project_snapshot(WORK)
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| matches!(r.queue, TaskQueue::Ready(_)))
    });

    let server = CadetService::new(machines.studio());
    server
        .create_task(
            "work",
            CreateDraft {
                title: "Remote narrow toolbar task".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let task = desk.wait_task(WORK, "Remote narrow toolbar task");

    machines.stop();
    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                title: Some("Remote narrow toolbar task (queued)".into()),
                ..Default::default()
            },
            cx,
        );
    });
    let waiting_id = format!("detail-sync-{}", task.uid);
    desk.wait("waiting outbox item", |w| {
        w.active_requests() == 0
            && !cadet_app::outbox::Outbox::open(&machines.mac())
                .unwrap()
                .waiting_changes()
                .unwrap()
                .is_empty()
    });

    desk.open_task(&task);
    desk.wait_control(&waiting_id);
    let viewport = gpui::size(px(640.), px(480.));
    resize_window(&mut desk.cx, viewport);
    let _ = tab_until(&mut desk.cx, "sidebar-resize-handle", false);
    press_key(&mut desk.cx, "end");
    assert_eq!(desk.read(|w| w.sidebar_width()), 280);

    let toolbar = bounds_of(&mut desk.cx, "detail-breadcrumb");
    let back = bounds_of(&mut desk.cx, "detail-back-btn");
    let proj = bounds_of(&mut desk.cx, "detail-project-label");
    let copy_key = bounds_of(&mut desk.cx, "detail-copy-key-btn");
    let waiting = bounds_of(&mut desk.cx, &waiting_id);
    let delete_btn = bounds_of(&mut desk.cx, "detail-delete-btn");
    for (id, rect) in [
        ("detail-back-btn", back),
        ("detail-project-label", proj),
        ("detail-copy-key-btn", copy_key),
        (waiting_id.as_str(), waiting),
        ("detail-delete-btn", delete_btn),
    ] {
        assert!(
            rect.left() >= toolbar.left()
                && rect.right() <= toolbar.right()
                && rect.right() <= viewport.width
                && rect.top() >= toolbar.top()
                && rect.bottom() <= toolbar.bottom(),
            "360px remote toolbar: `{id}` ({rect:?}) exceeded toolbar ({toolbar:?}) or viewport ({viewport:?})"
        );
    }
    assert_no_overlap("detail-project-label", proj, &waiting_id, waiting);
    assert_no_overlap("detail-copy-key-btn", copy_key, &waiting_id, waiting);
    assert_no_overlap(&waiting_id, waiting, "detail-delete-btn", delete_btn);
    assert_no_overlap(
        "detail-project-label",
        proj,
        "detail-delete-btn",
        delete_btn,
    );
}
