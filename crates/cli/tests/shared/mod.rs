#![allow(dead_code)]

use std::path::Path;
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

// Whatever the developer exported goes out of the child's view: every `CADET_*`,
// and the global and system Git settings. What a test sets afterwards stays set.
pub fn isolate(cmd: &mut std::process::Command) {
    for (key, _) in
        std::env::vars_os().filter(|(key, _)| key.to_string_lossy().starts_with("CADET_"))
    {
        cmd.env_remove(key);
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
}

// Every CLI test starts Cadet here.
pub fn cadet(home: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_cadet"));
    isolate(&mut cmd);
    cmd.env("CADET_HOME", home);
    cmd
}
