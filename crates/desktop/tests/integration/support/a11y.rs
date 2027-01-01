use cadet_desktop::service::TaskRef;
use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};
use serde_json::Value;

use super::desk::Desk;

pub fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
}

pub fn node(cx: &mut VisualTestContext, id: &str) -> Option<Value> {
    cx.simulate_accessibility_activation();
    draw(cx);
    let raw = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    let tree: Value = serde_json::from_str(&raw).unwrap();
    let wanted = format!("Name(\"{id}\")");
    tree["nodes"]
        .as_object()?
        .values()
        .find(|node| node["element_id"] == wanted.as_str())
        .cloned()
}

pub fn row_label(desk: &mut Desk, task: &TaskRef) -> String {
    let id = format!("task-row-{}-{}", task.project_id, task.uid);
    node(&mut desk.cx, &id).expect(&id)["aria"]["label"]
        .as_str()
        .unwrap()
        .to_string()
}

pub fn focused(cx: &mut VisualTestContext, id: &str) -> bool {
    draw(cx);
    let raw = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    let tree: Value = serde_json::from_str(&raw).unwrap();
    let wanted = format!("Name(\"{id}\")");
    tree["gpui_focus"]
        .as_str()
        .is_some_and(|key| tree["nodes"][key]["element_id"] == wanted.as_str())
}

pub fn press(cx: &mut VisualTestContext, key: &'static str) {
    let keystroke = Keystroke::parse(key).unwrap();
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
    draw(cx);
}

pub fn tab_to(cx: &mut VisualTestContext, id: &str) {
    for _ in 0..80 {
        if focused(cx, id) {
            return;
        }
        press(cx, "tab");
    }
    panic!("tab never reached {id}");
}

pub fn open_list_settings(desk: &mut Desk, cx: &mut TestAppContext) -> VisualTestContext {
    desk.act(|view, _, cx| view.open_preferences(cx));
    let handle = desk
        .read(|view| view.settings_controller().slot().handle())
        .unwrap();
    let mut settings = VisualTestContext::from_window(handle, cx);
    settings.simulate_accessibility_activation();
    tab_to(&mut settings, "List");
    press(&mut settings, "space");
    settings
}
