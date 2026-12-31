use std::path::PathBuf;
use std::time::Duration;

pub mod app_identity;
pub mod assets;
pub mod db_stamp;
pub mod draft_watcher;
pub mod list_items;
pub mod markdown_stamp;
pub mod menus;
pub mod prefs;
pub mod remote;
pub mod service;
pub mod shortcuts;
pub mod state;
mod task_changes;
mod task_sync;
pub mod theme;
pub mod views;
pub mod watcher;
pub mod window;
pub mod worker;

#[derive(Debug, Clone)]
pub struct DesktopConfig {
    pub cadet_home: PathBuf,
    pub enable_global_hotkeys: bool,
    pub enable_watcher: bool,
    pub watcher_poll_interval: Option<Duration>,
}

impl DesktopConfig {
    pub fn from_env() -> Self {
        Self {
            cadet_home: cadet_registry::Registry::home(),
            enable_global_hotkeys: true,
            enable_watcher: true,
            watcher_poll_interval: None,
        }
    }
}
