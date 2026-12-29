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
