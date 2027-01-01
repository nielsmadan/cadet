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
    find_node(&tree(cx), id).cloned()
}

pub fn row_label(desk: &mut Desk, task: &TaskRef) -> String {
    let id = format!("task-row-{}-{}", task.project_id, task.uid);
    node(&mut desk.cx, &id).expect(&id)["aria"]["label"]
        .as_str()
        .unwrap()
        .to_string()
}

pub fn focused(cx: &mut VisualTestContext, id: &str) -> bool {
    let tree = tree(cx);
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

pub fn tree(vcx: &mut VisualTestContext) -> Value {
    vcx.run_until_parked();
    draw(vcx);
    let raw = vcx
        .update(|window, _| window.debug_a11y_tree_json())
        .expect("accessibility tree should be active");
    serde_json::from_str(&raw).expect("valid a11y tree json")
}

pub fn wait_for_tree(
    vcx: &mut VisualTestContext,
    what: &str,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let value = tree(vcx);
        if pred(&value) {
            return value;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn element_name(node: &Value) -> Option<&str> {
    let raw = node.get("element_id")?.as_str()?;
    Some(
        raw.strip_prefix("Name(\"")
            .and_then(|rest| rest.strip_suffix("\")"))
            .unwrap_or(raw),
    )
}

pub fn find_node<'a>(tree: &'a Value, id: &str) -> Option<&'a Value> {
    tree.get("nodes")?
        .as_object()?
        .values()
        .find(|node| element_name(node) == Some(id))
}

pub fn node_is_actionable(node: &Value) -> bool {
    node["aria"]
        .get("on_action")
        .and_then(|v| v.as_array())
        .is_some_and(|actions| {
            actions.iter().any(|a| a == "Focus") && actions.iter().any(|a| a == "Click")
        })
}

pub fn tab_collect_stops(
    vcx: &mut VisualTestContext,
    backwards: bool,
    limit: usize,
) -> Vec<String> {
    let key = if backwards { "shift-tab" } else { "tab" };
    let mut visited = Vec::with_capacity(limit);
    for _ in 0..limit {
        press(vcx, key);
        let value = tree(vcx);
        if let Some(id) = value
            .get("gpui_focus")
            .and_then(Value::as_str)
            .and_then(|key| value.get("nodes").and_then(|nodes| nodes.get(key)))
            .and_then(|node| element_name(node))
        {
            visited.push(id.to_owned());
        }
    }
    visited
}
