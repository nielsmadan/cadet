use std::process::Output;

// Without a terminal, `undo` names the last change and exits 1.
pub fn last_change(undo: &Output) -> String {
    let log = String::from_utf8_lossy(&undo.stderr);
    assert_eq!(undo.status.code(), Some(1), "{log}");
    let id = log
        .split_once("`cadet undo --op ")
        .and_then(|(_, rest)| rest.split(['`', ' ']).next());
    id.unwrap_or_else(|| panic!("no id in: {log}")).to_owned()
}
