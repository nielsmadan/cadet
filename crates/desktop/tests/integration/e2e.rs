use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cadet_core::{Priority, Task, TaskKey};
use cadet_desktop::DesktopConfig;
use cadet_desktop::prefs::{DesktopPrefs, ThemeMode};
use cadet_desktop::service::{CadetService, CreateDraft};
use cadet_desktop::shortcuts::{AppAction, CTX_APP, SHORTCUTS_FILE};
use cadet_desktop::state::{AppModel, NavTarget, SmartView};
use cadet_desktop::theme::CadetPalette;
use cadet_desktop::window::CadetWindow;
use cadet_registry::{BackendKind, Project, Registry};
use gpui::{
    AnyWindowHandle, AppContext as _, Keystroke, Modifiers, TestAppContext, VisualTestContext,
};
use gpui_component::{ActiveTheme as _, Root, WindowExt as _};
use gpui_shortcutkit::SAVE_DEBOUNCE_DURATION;
use gpui_shortcutkit::action::{ActionRef, ShortcutAction as _};
use gpui_shortcutkit::shortcut::Shortcut;

fn test_today() -> jiff::civil::Date {
    jiff::civil::date(2026, 8, 10)
}

fn write_project_toml(path: &Path, id: &str, name: &str, prefix: &str, workflow: &str) {
    let src = format!(
        "[project]\nid = \"{id}\"\nname = \"{name}\"\nprefix = \"{prefix}\"\n\n\
         [tasks]\nmatch = \"frontmatter\"\n\n\
         [workflow]\n{workflow}\n"
    );
    std::fs::write(path, src).unwrap();
}

fn seed_md_and_db() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = root.join("cadet");
    let md_dir = root.join("md");
    let db_path = root.join("local.db");
    std::fs::create_dir_all(&md_dir).unwrap();
    let std_wf =
        "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
    write_project_toml(&md_dir.join("project.toml"), "md", "Markdown", "MD", std_wf);
    write_project_toml(
        &db_path.with_extension("toml"),
        "db",
        "Local DB",
        "DB",
        std_wf,
    );
    cadet_backend_local_db::LocalDbBackend::initialize(&cadet_backend_local_db::Place::new(
        db_path.clone(),
        db_path.with_extension("toml"),
    ))
    .unwrap();
    let mut reg = Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(Project {
        id: "md".into(),
        path: Some(md_dir.clone()),
        place: None,
        backend: BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.upsert_project(Project {
        id: "db".into(),
        path: Some(db_path.clone()),
        place: None,
        backend: BackendKind::LocalDb,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.set_default("md").unwrap();
    reg.save().unwrap();
    (dir, home, md_dir, db_path)
}

fn wait_until(
    vcx: &mut VisualTestContext,
    timeout: Duration,
    mut pred: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + timeout.max(Duration::from_secs(15));
    loop {
        vcx.run_until_parked();
        if pred(vcx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for expected desktop state"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn open_window_with_config(
    config: DesktopConfig,
    cx: &mut TestAppContext,
) -> (
    gpui::Entity<CadetWindow>,
    AnyWindowHandle,
    VisualTestContext,
) {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let mut view_slot = None;
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new(config, window, cx);
            win.set_today_override(Some(test_today()));
            win
        });
        view_slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = view_slot.unwrap();
    let handle: AnyWindowHandle = window.into();
    let vcx = VisualTestContext::from_window(handle, cx);
    (view, handle, vcx)
}

fn open_test_window(
    cadet_home: PathBuf,
    cx: &mut TestAppContext,
) -> (
    gpui::Entity<CadetWindow>,
    AnyWindowHandle,
    VisualTestContext,
) {
    open_window_with_config(
        DesktopConfig {
            cadet_home,
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        },
        cx,
    )
}

#[gpui::test]
fn command_palette_filters_jumps_project_and_executes_state_change(cx: &mut TestAppContext) {
    let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
    let svc = CadetService::new(home.clone());
    svc.create_task(
        "md",
        CreateDraft {
            title: "Markdown seed task".into(),
            ..Default::default()
        },
        test_today(),
    )
    .unwrap();
    svc.create_task(
        "db",
        CreateDraft {
            title: "Database target task".into(),
            ..Default::default()
        },
        test_today(),
    )
    .unwrap();

    let (win, handle, mut vcx) = open_test_window(home.clone(), cx);
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.model().workspace_loaded && w.model().project_snapshot("db").is_some()
        })
    });

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-k").unwrap());
    vcx.run_until_parked();

    let window_id = handle.window_id();
    let palette_view = win.read_with(&vcx, |w, cx| {
        assert!(w.shortcuts().registry.read(cx).is_window_owned(window_id));
        w.shortcuts()
            .active_palette_view()
            .expect("palette sheet should open on Cmd+K")
    });
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let scored_initial = vcx.read(|cx| {
        win.read(cx)
            .shortcuts()
            .palette
            .read(cx)
            .scored_commands("", window_id, cx)
            .into_iter()
            .map(|c| c.command.display_name)
            .collect::<Vec<_>>()
    });
    assert!(
        scored_initial.iter().any(|n| n == "Project: Local DB"),
        "expected project command in palette: {scored_initial:?}"
    );
    assert!(
        scored_initial
            .iter()
            .any(|n| n == "DB-1 · Database target task"),
        "expected task command in palette: {scored_initial:?}"
    );

    vcx.simulate_input("Project: Local DB");
    vcx.run_until_parked();
    let query = palette_view.read_with(&vcx, |v, cx| v.search_input().read(cx).value().to_string());
    assert_eq!(query, "Project: Local DB");

    vcx.simulate_keystrokes("enter");
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, cx| {
            w.model().nav == NavTarget::Project("db".into())
                && w.shortcuts().active_palette_view().is_none()
                && !w.shortcuts().registry.read(cx).is_window_owned(window_id)
        })
    });
    assert_eq!(
        win.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.key.clone())),
        Some(TaskKey::new("DB", 1))
    );

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-k").unwrap());
    vcx.run_until_parked();
    assert!(win.read_with(&vcx, |w, _| w.shortcuts().active_palette_view().is_some()));

    vcx.simulate_input("Move DB-1 to doing");
    vcx.run_until_parked();
    vcx.simulate_keystrokes("enter");

    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.active_requests() == 0
                && w.model()
                    .project_snapshot("db")
                    .and_then(|p| p.tasks.first())
                    .is_some_and(|t| t.summary.state == "doing")
        })
    });

    let reloaded = CadetService::new(home)
        .load_project("db", test_today())
        .unwrap();
    assert_eq!(reloaded.tasks[0].summary.state, "doing");
}

#[gpui::test]
fn legend_suppresses_list_and_preferences_rebinds_and_persists_across_windows(
    cx: &mut TestAppContext,
) {
    let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
    let svc = CadetService::new(home.clone());
    svc.create_task(
        "md",
        CreateDraft {
            title: "First task".into(),
            ..Default::default()
        },
        test_today(),
    )
    .unwrap();
    svc.create_task(
        "md",
        CreateDraft {
            title: "Second task".into(),
            ..Default::default()
        },
        test_today(),
    )
    .unwrap();

    let (win, handle, mut vcx) = open_test_window(home.clone(), cx);
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.model().workspace_loaded
                && w.model()
                    .project_snapshot("md")
                    .is_some_and(|p| p.tasks.len() == 2)
        })
    });
    assert_eq!(
        win.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.key.clone())),
        Some(TaskKey::new("MD", 1))
    );

    vcx.dispatch_keystroke(handle, Keystroke::parse("shift-/").unwrap());
    vcx.run_until_parked();

    let window_id = handle.window_id();
    let legend_view = win.read_with(&vcx, |w, cx| {
        assert!(w.shortcuts().registry.read(cx).is_window_owned(window_id));
        w.shortcuts()
            .active_legend_view()
            .expect("legend dialog should open on shift-/")
    });
    assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

    let legend_entries = vcx.update(|window, cx| {
        legend_view
            .read(cx)
            .resolved_bindings(window, cx)
            .groups
            .into_iter()
            .flat_map(|g| g.entries)
            .filter(|e| !e.effective_shortcuts.is_empty())
            .map(|e| e.action_id)
            .collect::<Vec<_>>()
    });
    assert!(
        legend_entries.iter().any(|id| id == "command_palette"),
        "expected command_palette in legend: {legend_entries:?}"
    );
    assert!(
        legend_entries.iter().any(|id| id == "next_task"),
        "expected next_task in legend: {legend_entries:?}"
    );

    vcx.simulate_keystrokes("j x");
    vcx.run_until_parked();
    assert_eq!(
        win.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.key.clone())),
        Some(TaskKey::new("MD", 1))
    );
    assert_eq!(
        win.read_with(&vcx, |w, _| w.model().project_snapshot("md").unwrap().tasks
            [0]
        .summary
        .state
        .clone()),
        "todo"
    );

    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(win.read_with(&vcx, |w, cx| {
        !w.shortcuts().registry.read(cx).is_window_owned(window_id)
    }));

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-,").unwrap());
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.settings_controller().slot().handle().is_some()
                && w.settings_controller().active_view().is_some()
        })
    });

    let (settings_handle, settings_view) = win.read_with(&vcx, |w, _| {
        (
            w.settings_controller().slot().handle().unwrap(),
            w.settings_controller().active_view().unwrap(),
        )
    });
    assert_eq!(vcx.read(|cx| cx.windows().len()), 2);

    let action = ActionRef::new(CTX_APP, AppAction::NewTask.id());
    let recorder = settings_view.read_with(&vcx, |sv, cx| {
        sv.preferences_view()
            .read(cx)
            .key_bindings()
            .read(cx)
            .row_for(&action)
            .expect("new_task row should exist in ShortcutPreferencesView")
            .read(cx)
            .primary_recorder()
            .clone()
    });

    let mut settings_vcx = VisualTestContext::from_window(settings_handle, cx);
    settings_vcx.update(|window, cx| {
        recorder.update(cx, |rec, cx| rec.start_recording(window, cx));
    });
    settings_vcx.run_until_parked();
    settings_vcx.dispatch_keystroke(settings_handle, Keystroke::parse("alt-cmd-n").unwrap());
    settings_vcx.run_until_parked();

    let expected_shortcut = Shortcut::parse_ascii("opt+cmd+n").unwrap();
    let recorded = win.read_with(&settings_vcx, |w, cx| {
        w.shortcuts().registry.read(cx).shortcuts_for(&action)
    });
    assert_eq!(recorded, vec![expected_shortcut.clone()]);

    settings_vcx
        .executor()
        .advance_clock(SAVE_DEBOUNCE_DURATION + Duration::from_millis(50));
    settings_vcx.run_until_parked();

    let shortcuts_path = home.join(SHORTCUTS_FILE);
    let saved_toml = std::fs::read_to_string(&shortcuts_path).unwrap();
    assert!(
        saved_toml.contains("new_task"),
        "expected new_task override in {shortcuts_path:?}:\n{saved_toml}"
    );

    let _ = settings_handle.update(cx, |_, window, _| window.remove_window());
    let _ = handle.update(cx, |_, window, _| window.remove_window());
    cx.run_until_parked();
    assert_eq!(cx.read(|cx| cx.windows().len()), 0);

    let (fresh_win, fresh_handle, mut fresh_vcx) = open_test_window(home, cx);
    wait_until(&mut fresh_vcx, Duration::from_secs(5), |vcx| {
        fresh_win.read_with(vcx, |w, _| w.model().workspace_loaded)
    });

    fresh_vcx.simulate_keystrokes("c");
    fresh_vcx.run_until_parked();
    assert!(fresh_win.read_with(&fresh_vcx, |w, _| w.quick_create_view().is_none()));

    fresh_vcx.dispatch_keystroke(fresh_handle, Keystroke::parse("alt-cmd-n").unwrap());
    fresh_vcx.run_until_parked();
    assert!(fresh_win.read_with(&fresh_vcx, |w, _| w.quick_create_view().is_some()));
}

#[gpui::test]
fn theme_toggle_cycles_modes_updates_theme_and_persists_desktop_toml(cx: &mut TestAppContext) {
    let (_dir, home, _md_dir, _db_path) = seed_md_and_db();
    let (win, handle, mut vcx) = open_test_window(home.clone(), cx);
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| w.model().workspace_loaded)
    });
    assert_eq!(
        win.read_with(&vcx, |w, _| w.prefs().theme_mode),
        ThemeMode::System
    );

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-shift-l").unwrap());
    vcx.run_until_parked();
    assert_eq!(
        win.read_with(&vcx, |w, _| w.prefs().theme_mode),
        ThemeMode::Dark
    );
    vcx.read(|cx| {
        assert!(cx.theme().is_dark());
        assert_eq!(cx.theme().background, CadetPalette::dark().canvas);
    });
    let (persisted, notice) = DesktopPrefs::load_from(&home);
    assert_eq!(notice, None);
    assert_eq!(persisted.theme_mode, ThemeMode::Dark);

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-shift-l").unwrap());
    vcx.run_until_parked();
    assert_eq!(
        win.read_with(&vcx, |w, _| w.prefs().theme_mode),
        ThemeMode::Light
    );
    vcx.read(|cx| {
        assert!(!cx.theme().is_dark());
        assert_eq!(cx.theme().background, CadetPalette::light().canvas);
    });
    let (persisted, notice) = DesktopPrefs::load_from(&home);
    assert_eq!(notice, None);
    assert_eq!(persisted.theme_mode, ThemeMode::Light);

    vcx.dispatch_keystroke(handle, Keystroke::parse("cmd-shift-l").unwrap());
    vcx.run_until_parked();
    assert_eq!(
        win.read_with(&vcx, |w, _| w.prefs().theme_mode),
        ThemeMode::System
    );
    let (persisted, notice) = DesktopPrefs::load_from(&home);
    assert_eq!(notice, None);
    assert_eq!(persisted.theme_mode, ThemeMode::System);
}

#[gpui::test]
fn external_markdown_edit_triggers_watcher_refresh_and_preserves_selection(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("cadet");
    let md_dir = dir.path().join("md");
    std::fs::create_dir_all(&md_dir).unwrap();
    write_project_toml(
        &md_dir.join("project.toml"),
        "md",
        "Markdown",
        "MD",
        "states = [\"todo\", \"doing\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]",
    );
    let mut reg = Registry::load_from(home.clone()).unwrap();
    reg.upsert_project(Project {
        id: "md".into(),
        path: Some(md_dir.clone()),
        place: None,
        backend: BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.set_default("md").unwrap();
    reg.save().unwrap();

    let svc = CadetService::new(home.clone());
    svc.create_task(
        "md",
        CreateDraft {
            title: "First task".into(),
            ..Default::default()
        },
        test_today(),
    )
    .unwrap();
    let created = svc
        .create_task(
            "md",
            CreateDraft {
                title: "Original second title".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
    let second_uid = created.created.uid.clone();

    let (win, _handle, mut vcx) = open_window_with_config(
        DesktopConfig {
            cadet_home: home,
            enable_global_hotkeys: false,
            enable_watcher: true,
            watcher_poll_interval: Some(Duration::from_millis(50)),
        },
        cx,
    );
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.model()
                .project_snapshot("md")
                .is_some_and(|p| p.tasks.len() == 2 && !p.known_paths.is_empty())
        })
    });
    win.read_with(&vcx, |w, _| w.flush_watcher());

    vcx.simulate_keystrokes("j");
    vcx.run_until_parked();
    assert_eq!(
        win.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.uid.clone())),
        Some(second_uid.clone())
    );

    let md_files: Vec<PathBuf> = std::fs::read_dir(&md_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .collect();
    let target_file = md_files
        .into_iter()
        .find(|p| {
            std::fs::read_to_string(p)
                .map(|s| s.contains(&second_uid))
                .unwrap_or(false)
        })
        .expect("MD-2 markdown file should exist on disk");

    let original = std::fs::read_to_string(&target_file).unwrap();
    let updated = original.replace("Original second title", "Edited externally on disk");
    assert_ne!(original, updated);
    std::fs::write(&target_file, updated).unwrap();

    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| {
            w.model().project_snapshot("md").is_some_and(|p| {
                p.tasks.iter().any(|t| {
                    t.summary.uid == second_uid && t.summary.title == "Edited externally on disk"
                })
            })
        })
    });

    assert_eq!(
        win.read_with(&vcx, |w, _| w
            .model()
            .selected_task()
            .map(|t| t.uid.clone())),
        Some(second_uid)
    );
}

#[gpui::test]
fn empty_cadet_home_renders_onboarding_empty_state_without_errors(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let empty_home = dir.path().join("empty-cadet-home");

    let (win, _handle, mut vcx) = open_test_window(empty_home, cx);
    wait_until(&mut vcx, Duration::from_secs(5), |vcx| {
        win.read_with(vcx, |w, _| w.model().workspace_loaded)
    });

    win.read_with(&vcx, |w, _| {
        assert!(w.model().snapshot.projects.is_empty());
        assert_eq!(w.model().snapshot.registry_error, None);
        assert!(w.model().visible_groups().is_empty());
        assert!(!w.prefs().save_blocked);
    });

    vcx.update(|window, cx| {
        let _ = window.draw(cx);
    });
    vcx.run_until_parked();
    assert!(
        vcx.debug_bounds("empty-no-projects").is_some(),
        "onboarding empty state should render cleanly"
    );
}

struct ListDesk {
    _dir: tempfile::TempDir,
    service: CadetService,
    project: &'static str,
    view: gpui::Entity<CadetWindow>,
    vcx: VisualTestContext,
}

impl ListDesk {
    // `count` open tasks named "task 1" and so on, in the order the list shows them.
    fn open(project: &'static str, count: usize, cx: &mut TestAppContext) -> Self {
        let (dir, home, _, _) = seed_md_and_db();
        let service = CadetService::new(home.clone());
        for n in 1..=count {
            let draft = CreateDraft {
                title: format!("task {n}"),
                ..Default::default()
            };
            service.create_task(project, draft, test_today()).unwrap();
        }
        let (view, _, vcx) = open_test_window(home, cx);
        let mut desk = Self {
            _dir: dir,
            service,
            project,
            view,
            vcx,
        };
        desk.settle();
        desk.act(|w, window, cx| w.select_nav(NavTarget::Project(project.into()), window, cx));
        desk
    }

    fn act(
        &mut self,
        act: impl FnOnce(&mut CadetWindow, &mut gpui::Window, &mut gpui::Context<CadetWindow>),
    ) {
        let view = self.view.clone();
        self.vcx
            .update(|window, cx| view.update(cx, |w, cx| act(w, window, cx)));
        self.vcx.run_until_parked();
    }

    fn settle(&mut self) {
        let view = self.view.clone();
        wait_until(&mut self.vcx, Duration::from_secs(5), |vcx| {
            view.read_with(vcx, |w, _| {
                w.model().workspace_loaded && w.active_requests() == 0
            })
        });
    }

    fn press(&mut self, keys: &str) {
        self.vcx.simulate_keystrokes(keys);
        self.settle();
    }

    fn hold(&mut self, key: &'static str) {
        self.vcx.simulate_event(gpui::KeyDownEvent {
            keystroke: Keystroke::parse(key).unwrap(),
            is_held: true,
            prefer_character_input: false,
        });
        self.settle();
    }

    fn select(&mut self, title: &str) {
        for key in ["j"; 20].into_iter().chain(["k"; 20]) {
            if self.selected() == title {
                return;
            }
            self.press(key);
        }
        panic!("`{title}` is not in the list");
    }

    fn selected(&self) -> String {
        self.view.read_with(&self.vcx, |w, _| {
            w.model()
                .selected_row()
                .map(|row| row.summary.title)
                .unwrap_or_default()
        })
    }

    fn toast(&self) -> String {
        self.view
            .read_with(&self.vcx, |w, _| w.model().transient_toast.clone())
            .unwrap_or_default()
    }

    fn titles(&self) -> Vec<String> {
        self.tasks().into_keys().collect()
    }

    fn done(&self) -> Vec<String> {
        let tasks = self.tasks().into_iter();
        tasks
            .filter(|(_, task)| task.state == "done")
            .map(|(title, _)| title)
            .collect()
    }

    fn finish_here(&mut self, titles: &[&str]) {
        for title in titles {
            self.select(title);
            self.press("x");
        }
    }

    fn question(&self) -> Option<(String, String)> {
        self.vcx.read(|cx| {
            let question = self.view.read(cx).undo_dialog()?.read(cx).question();
            Some((question.headline(), question.details().join("\n")))
        })
    }

    // Presses the undo keys and expects a question, with every task left as it was.
    fn asked_by_undo(&mut self) -> (String, String) {
        let before = self.tasks();
        self.press("cmd-z");
        assert_eq!(self.tasks(), before);
        self.question().expect("a question")
    }

    fn states(&self) -> Vec<String> {
        self.tasks().into_values().map(|task| task.state).collect()
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self._dir.path().join(name)
    }

    // As another program would, with the app told by a refresh.
    fn finish_elsewhere(&mut self, title: &str) {
        self.move_elsewhere(title, "done");
    }

    fn finish_unseen(&self, title: &str) {
        self.move_unseen(title, "done");
    }

    fn move_elsewhere(&mut self, title: &str, state: &str) {
        self.move_unseen(title, state);
        self.refresh();
    }

    fn move_unseen(&self, title: &str, state: &str) {
        self.service
            .move_task(self.project, &self.uid(title), state, test_today())
            .unwrap();
    }

    // Tasks in the project that this desk is not about.
    fn fill_other_project(&mut self, titles: &[&str]) -> &'static str {
        let other = if self.project == "db" { "md" } else { "db" };
        for title in titles {
            let draft = CreateDraft {
                title: (*title).into(),
                ..Default::default()
            };
            self.service
                .create_task(other, draft, test_today())
                .unwrap();
        }
        self.refresh();
        other
    }

    fn forget_project(&mut self, project: &str) {
        self.drop_from_registry(project);
        self.refresh();
    }

    fn drop_from_registry(&self, project: &str) {
        let mut registry = Registry::load_from(self._dir.path().join("cadet")).unwrap();
        assert!(registry.remove_project(project));
        registry.save().unwrap();
    }

    fn create_elsewhere(&self, title: &str) {
        let draft = CreateDraft {
            title: title.into(),
            ..Default::default()
        };
        self.service
            .create_task(self.project, draft, test_today())
            .unwrap();
    }

    fn refresh(&mut self) {
        self.act(|w, _, cx| w.request_refresh_workspace(cx));
        self.settle();
    }

    // By title, as the files or the database have them.
    fn tasks(&self) -> BTreeMap<String, Task> {
        let snapshot = self
            .service
            .load_project(self.project, test_today())
            .unwrap();
        let load = |uid: &str| self.service.load_task_detail(self.project, uid).unwrap();
        snapshot
            .tasks
            .iter()
            .map(|row| load(&row.summary.uid).task)
            .map(|task| (task.title.clone(), task))
            .collect()
    }

    fn uid(&self, title: &str) -> String {
        self.tasks()[title].uid.as_str().to_string()
    }

    fn click_row(&mut self, title: &str) {
        let id: &'static str =
            Box::leak(format!("task-row-{}-{}", self.project, self.uid(title)).into_boxed_str());
        self.vcx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let row = self.vcx.debug_bounds(id).expect(id);
        self.vcx.simulate_click(row.center(), Modifiers::default());
        self.settle();
    }

    fn asks(&mut self) -> bool {
        self.vcx
            .update(gpui_component::WindowExt::has_active_dialog)
    }
}

#[gpui::test]
fn finishing_a_task_selects_the_row_that_took_its_place(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 3");

    desk.press("x");
    assert_eq!(desk.selected(), "task 4");
    assert_eq!(desk.toast(), "DB-3 done");

    desk.press("x");
    assert_eq!(desk.selected(), "task 2");
    assert_eq!(desk.done(), ["task 3", "task 4"]);
}

#[gpui::test]
fn finishing_a_task_on_its_page_keeps_the_place_in_the_list(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 4, cx);
    desk.select("task 2");

    desk.press("enter");
    desk.press("x");
    desk.press("escape");

    assert_eq!(desk.selected(), "task 3");
    desk.press("x");
    assert_eq!(desk.done(), ["task 2", "task 3"]);
}

#[gpui::test]
fn a_held_key_changes_one_task(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");

    desk.press("x");
    for _ in 0..3 {
        desk.hold("x");
    }

    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_task_finished_elsewhere_does_not_pass_its_key_on(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");
    assert_eq!(desk.selected(), "task 3");

    desk.press("x x");
    assert_eq!(
        desk.toast(),
        "DB-2 is no longer in this list. Select a task first."
    );
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_task_finished_elsewhere_while_another_page_was_open_does_not_pass_its_key_on(
    cx: &mut TestAppContext,
) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.press("enter");
    desk.finish_elsewhere("task 2");
    desk.press("escape");
    assert_eq!(desk.selected(), "task 3");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_task_that_appears_after_the_only_one_left_waits_to_be_chosen(cx: &mut TestAppContext) {
    let mut at_once = ListDesk::open("db", 1, cx);
    at_once.create_elsewhere("task 2");
    at_once.finish_elsewhere("task 1");
    assert_eq!(at_once.selected(), "task 2");
    at_once.press("x");
    assert_eq!(
        at_once.toast(),
        "DB-1 is no longer in this list. Select a task first."
    );
    assert_eq!(at_once.done(), ["task 1"]);

    let mut later = ListDesk::open("db", 1, cx);
    later.finish_elsewhere("task 1");
    assert_eq!(later.selected(), "");
    later.create_elsewhere("task 2");
    later.refresh();
    later.press("x");
    assert_eq!(later.done(), ["task 1"]);

    later.press("j x");
    assert_eq!(later.done(), ["task 1", "task 2"]);
}

#[gpui::test]
fn a_task_that_comes_back_is_selected_again(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");
    desk.move_elsewhere("task 2", "todo");
    assert_eq!(desk.selected(), "task 2");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_question_about_a_task_that_left_the_list_is_still_about_that_task(cx: &mut TestAppContext) {
    type Answered = fn(Option<&Task>) -> bool;
    let questions: [(&str, &str, Answered); 5] = [
        ("s", "down enter", |task| task.unwrap().state == "doing"),
        ("p", "k enter", |task| {
            task.unwrap().priority == Priority::High
        }),
        ("d", "down enter", |task| {
            task.unwrap().due.as_deref() == Some("2026-08-11")
        }),
        ("t", "n e w enter cmd-enter", |task| {
            task.unwrap().tags == ["new"]
        }),
        ("shift-cmd-backspace", "enter", |task| task.is_none()),
    ];
    for (key, answer, answered) in questions {
        let mut desk = ListDesk::open("db", 4, cx);
        desk.select("task 2");
        desk.press(key);
        assert!(desk.asks(), "{key}");
        desk.finish_elsewhere("task 2");
        assert_eq!(desk.selected(), "task 3");
        let before = desk.tasks();

        desk.press(answer);

        let after = desk.tasks();
        assert!(!answered(before.get("task 2")), "{key}");
        assert!(answered(after.get("task 2")), "{key}");
        for other in ["task 1", "task 3", "task 4"] {
            assert_eq!(after[other], before[other], "{key}");
        }
    }
}

#[gpui::test]
fn choosing_a_row_ends_the_warning_about_the_one_that_left(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");

    desk.press("j");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2", "task 4"]);
}

#[gpui::test]
fn a_click_on_the_row_that_took_the_place_allows_changing_it(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");

    desk.click_row("task 3");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2", "task 3"]);
}

#[gpui::test]
fn opening_the_row_that_took_the_place_allows_changing_it(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");

    desk.press("enter");
    desk.press("escape");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2", "task 3"]);
}

#[gpui::test]
fn a_held_undo_takes_back_one_change(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 3, cx);
    desk.finish_here(&["task 1", "task 2", "task 3"]);

    desk.press("cmd-z");
    for _ in 0..3 {
        desk.hold("cmd-z");
    }

    assert_eq!(desk.done(), ["task 1", "task 2"]);
}

#[gpui::test]
fn an_undo_waits_for_the_one_before_it(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 3, cx);
    desk.finish_here(&["task 1", "task 2", "task 3"]);

    desk.act(|w, _, cx| {
        w.request_undo_current(cx);
        w.request_undo_current(cx);
        assert_eq!(
            w.model().transient_toast.as_deref(),
            Some("The last undo is still running.")
        );
    });
    desk.settle();

    assert_eq!(desk.done(), ["task 1", "task 2"]);

    desk.act(|w, _, cx| w.request_undo_current(cx));
    desk.settle();
    assert_eq!(desk.done(), ["task 1"]);
}

#[gpui::test]
fn a_task_finished_here_is_not_missed_when_a_refresh_overtakes_the_answer(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");

    desk.act(|w, _, cx| {
        let task = w.model().selected_task().cloned().unwrap();
        w.request_complete_task(task, cx);
        w.request_refresh_project("db", cx);
    });
    desk.settle();
    assert_eq!(desk.selected(), "task 3");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2", "task 3"]);
}

#[gpui::test]
fn a_change_made_here_does_not_hide_that_another_program_finished_the_task(
    cx: &mut TestAppContext,
) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.press("p");
    desk.press("k enter");
    desk.finish_elsewhere("task 2");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_refused_change_does_not_hide_that_another_program_finished_the_task(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.act(|w, _, cx| {
        let task = w.model().selected_task().cloned().unwrap();
        w.request_move_task(task, "no such state".into(), cx);
    });
    desk.settle();
    desk.finish_elsewhere("task 2");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_task_taken_back_here_passes_its_key_on(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 3, cx);
    desk.select("task 3");

    desk.press("cmd-z");
    desk.press("cmd-enter");
    assert_eq!(desk.selected(), "task 2");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_task_finished_and_taken_back_on_its_page_is_still_selected(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 4, cx);
    desk.select("task 2");

    desk.press("enter");
    desk.press("x");
    desk.press("cmd-z");
    desk.press("escape");

    assert_eq!(desk.selected(), "task 2");
}

#[gpui::test]
fn another_view_starts_at_the_top_from_the_page_of_a_task(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    let md = desk.fill_other_project(&["note 1", "note 2"]);
    desk.act(|w, window, cx| w.select_nav(NavTarget::Smart(SmartView::Active), window, cx));
    desk.select("task 2");
    desk.press("enter");

    desk.act(|w, window, cx| w.select_nav(NavTarget::Project(md.into()), window, cx));

    assert_eq!(desk.selected(), "note 1");
}

#[gpui::test]
fn another_view_ends_the_warning_and_a_filter_does_not(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_elsewhere("task 2");

    desk.act(|w, _, cx| w.toggle_eligible_filter(cx));
    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);

    desk.act(|w, window, cx| w.select_nav(NavTarget::Smart(SmartView::Active), window, cx));
    desk.press("x");
    assert_eq!(desk.done(), ["task 2", "task 3"]);
}

#[gpui::test]
fn a_search_that_hides_the_selected_task_starts_at_the_top(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 12, cx);
    desk.select("task 9");

    desk.press("/");
    desk.vcx.simulate_input("task 1");
    desk.press("enter");
    assert_eq!(desk.selected(), "task 1");

    desk.press("x");
    assert_eq!(desk.done(), ["task 1"]);
}

#[gpui::test]
fn keys_that_change_a_task_do_nothing_while_held(cx: &mut TestAppContext) {
    for on_page in [false, true] {
        let mut desk = ListDesk::open("db", 4, cx);
        desk.select("task 2");
        if on_page {
            desk.press("enter");
        }
        let before = desk.tasks();
        for key in ["s", "p", "d", "t", "x", "shift-cmd-backspace"] {
            desk.hold(key);
            assert!(!desk.asks(), "{key}");
        }
        assert_eq!(desk.tasks(), before);
        desk.press("s");
        assert!(desk.asks());
    }
}

#[gpui::test]
fn the_place_is_found_past_neighbours_that_left_too(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 5, cx);
    desk.select("task 2");
    desk.finish_unseen("task 3");
    desk.finish_elsewhere("task 2");
    assert_eq!(desk.selected(), "task 4");

    desk.press("j");
    desk.finish_unseen("task 4");
    desk.finish_elsewhere("task 5");
    assert_eq!(desk.selected(), "task 1");
}

#[gpui::test]
fn the_list_keeps_its_place_while_the_page_of_another_task_is_open(cx: &mut TestAppContext) {
    for comes_back in [false, true] {
        let mut desk = ListDesk::open("db", 4, cx);
        desk.select("task 2");
        desk.act(|w, window, cx| {
            let rows = w.model().flat_visible_tasks();
            let first = AppModel::task_ref(&rows[0]);
            w.push_detail(first, window, cx);
        });
        desk.settle();
        desk.finish_elsewhere("task 2");
        if comes_back {
            desk.move_elsewhere("task 2", "todo");
        }
        desk.press("escape");
        desk.press("x");

        assert_eq!(desk.selected(), "task 3", "{comes_back}");
        assert_eq!(desk.done(), ["task 2"], "{comes_back}");
    }
}

#[gpui::test]
fn a_page_whose_project_is_gone_does_not_pass_its_keys_on(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    let md = desk.fill_other_project(&["note 1", "note 2"]);
    desk.act(|w, window, cx| w.select_nav(NavTarget::Smart(SmartView::Active), window, cx));
    desk.select("note 1");
    desk.press("enter");
    desk.forget_project(md);
    let before = desk.tasks();

    for key in ["s", "p", "d", "t", "x", "shift-cmd-backspace"] {
        desk.press(key);
        assert!(!desk.asks(), "{key}");
    }
    assert_eq!(desk.tasks(), before);
    assert_eq!(
        desk.toast(),
        "MD-1 is no longer in this list. Select a task first."
    );

    desk.select("task 2");
    desk.finish_elsewhere("task 2");
    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn escape_before_the_undo_is_done_still_selects_the_task_it_brings_back(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 4, cx);
    desk.select("task 2");
    desk.press("enter");
    desk.press("x");

    desk.act(|w, window, cx| {
        w.request_undo_project("md".into(), cx);
        w.handle_detail_escape(window, cx);
    });
    desk.settle();

    assert_eq!(desk.selected(), "task 2");
}

#[gpui::test]
fn an_undo_does_not_hide_that_another_program_finished_the_task(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 4, cx);
    desk.select("task 2");
    desk.finish_unseen("task 2");
    desk.finish_unseen("task 4");

    desk.press("cmd-z");
    desk.press("cmd-enter");
    assert_eq!(desk.selected(), "task 3");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn an_overtaken_change_does_not_hide_that_another_program_finished_the_task_later(
    cx: &mut TestAppContext,
) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.act(|w, _, cx| {
        let task = w.model().selected_task().cloned().unwrap();
        w.request_move_task(task.clone(), "doing".into(), cx);
        w.request_move_task(task, "no such state".into(), cx);
    });
    desk.settle();
    desk.refresh();
    desk.finish_elsewhere("task 2");

    desk.press("x");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn an_edit_does_not_hide_that_another_program_finished_the_task(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    desk.select("task 2");
    desk.finish_unseen("task 2");

    desk.press("p");
    desk.press("k enter");
    assert_eq!(desk.selected(), "task 3");
    desk.press("x");

    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn a_page_that_closes_before_its_task_is_loaded_gives_the_list_its_keys(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("db", 4, cx);
    let md = desk.fill_other_project(&["note 1"]);
    desk.act(|w, window, cx| w.select_nav(NavTarget::Smart(SmartView::Active), window, cx));
    desk.select("note 1");
    desk.drop_from_registry(md);

    desk.act(|w, window, cx| {
        let task = w.model().selected_task().cloned().unwrap();
        w.push_detail(task, window, cx);
        w.request_refresh_workspace(cx);
    });
    desk.settle();
    assert_eq!(desk.selected(), "task 1");

    desk.press("j");
    assert_eq!(desk.selected(), "task 2");
}

#[gpui::test]
fn undo_asks_before_it_takes_back_a_change_that_was_not_made_here(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 2, cx);
    desk.finish_here(&["task 1"]);
    desk.move_elsewhere("task 2", "doing");

    let (headline, details) = desk.asked_by_undo();
    assert_eq!(headline, "Take back the last change in Markdown?");
    assert!(details.contains("“MD-2 -> doing”, 20"), "{details}");
    let after = "Afterwards: MD-2 “task 2” has state “todo” again.";
    assert!(details.contains(after), "{details}");

    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["done", "todo"]);
    assert_eq!(
        desk.toast(),
        "Took back “MD-2 -> doing”. MD-2 “task 2” has state “todo” again."
    );
    desk.press("cmd-z");
    assert_eq!(desk.states(), ["todo", "todo"]);
}

#[gpui::test]
fn undo_asks_when_nothing_was_changed_here_and_enter_cancels(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 2, cx);
    for cancel in ["enter", "escape"] {
        let (_, details) = desk.asked_by_undo();
        let after = "Afterwards: MD-2 “task 2” is removed again.";
        assert!(details.contains(after), "{details}");
        desk.press(cancel);
        assert_eq!(desk.question(), None);
        assert_eq!(desk.titles(), ["task 1", "task 2"]);
    }
}

#[gpui::test]
fn a_change_that_lands_while_undo_asks_is_asked_about_as_well(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 2, cx);
    desk.move_elsewhere("task 1", "doing");
    desk.asked_by_undo();
    desk.move_unseen("task 2", "doing");

    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["doing", "doing"]);
    let (_, details) = desk.question().expect("another question");
    assert!(details.contains("“MD-2 -> doing”"), "{details}");
    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["doing", "todo"]);
}

#[gpui::test]
fn undo_takes_back_the_last_change_when_a_refresh_overtakes_its_answer(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 1, cx);
    let folder = desk.path("second");
    std::fs::create_dir(&folder).unwrap();
    let workflow = "states = [\"todo\", \"done\"]\ninitial = \"todo\"\nterminal = [\"done\"]";
    write_project_toml(
        &folder.join("project.toml"),
        "second",
        "Second",
        "SE",
        workflow,
    );
    let mut registry = Registry::load_from(desk.path("cadet")).unwrap();
    registry.upsert_project(Project {
        id: "second".into(),
        path: Some(folder),
        place: None,
        backend: BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    registry.save().unwrap();
    let draft = CreateDraft {
        title: "other".into(),
        ..Default::default()
    };
    desk.service
        .create_task("second", draft, test_today())
        .unwrap();
    desk.refresh();
    let state_in_second = |desk: &ListDesk| {
        let second = desk.service.load_project("second", test_today()).unwrap();
        second.tasks[0].summary.state.clone()
    };

    desk.finish_here(&["task 1"]);
    desk.act(|w, window, cx| {
        let rows = &w.model().project_snapshot("second").unwrap().tasks;
        let task = AppModel::task_ref(&rows[0]);
        w.request_move_task(task, "done".into(), cx);
        w.request_refresh_project("second", cx);
        w.select_nav(NavTarget::Smart(SmartView::All), window, cx);
    });
    desk.settle();
    assert_eq!(state_in_second(&desk), "done");

    desk.act(|w, _, cx| {
        w.request_undo_current(cx);
        w.request_refresh_project("second", cx);
    });
    desk.settle();
    assert_eq!(state_in_second(&desk), "todo");
    assert_eq!(desk.done(), ["task 1"]);
    assert_eq!(
        desk.toast(),
        "Took back “SE-1 -> done”. SE-1 “other” has state “todo” again."
    );

    desk.service
        .create_task(
            "md",
            CreateDraft {
                title: "elsewhere".into(),
                ..Default::default()
            },
            test_today(),
        )
        .unwrap();
    let (headline, _) = desk.asked_by_undo();
    assert_eq!(headline, "Take back the last change in Markdown?");
}

#[gpui::test]
fn undo_waits_for_a_change_that_is_still_being_saved(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 2, cx);
    desk.finish_here(&["task 1"]);
    desk.select("task 2");
    for view in [
        NavTarget::Project("md".into()),
        NavTarget::Smart(SmartView::All),
    ] {
        desk.act(|w, window, cx| {
            let rows = &w.model().project_snapshot("md").unwrap().tasks;
            let task = AppModel::task_ref(&rows[0]);
            w.select_nav(view, window, cx);
            w.request_move_task(task, "no such state".into(), cx);
            w.request_undo_current(cx);
            assert_eq!(
                w.model().transient_toast.as_deref(),
                Some("Your last change is still being saved. Undo it once that is done.")
            );
        });
        desk.settle();
        assert_eq!(desk.done(), ["task 1"]);
    }
}

#[gpui::test]
fn undo_says_what_a_hand_edit_would_lose(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 1, cx);
    desk.finish_here(&["task 1"]);
    let file = desk.path("md/task-1.md");
    let by_hand = std::fs::read_to_string(&file).unwrap() + "by hand\n";
    std::fs::write(&file, &by_hand).unwrap();

    let (headline, details) = desk.asked_by_undo();
    assert_eq!(headline, "Undo in Markdown would not be clean");
    let lost = "What anyone changed in task-1.md since then is lost.";
    assert!(details.contains(lost), "{details}");
    assert!(
        details.starts_with("Reason: task-1.md was changed"),
        "{details}"
    );
    desk.press("escape");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), by_hand);

    desk.asked_by_undo();
    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["todo"]);
    assert!(
        desk.toast().ends_with("and its earlier text again."),
        "{}",
        desk.toast()
    );
}

#[gpui::test]
fn undo_never_passes_a_change_of_its_own_that_was_not_recorded_without_asking(
    cx: &mut TestAppContext,
) {
    let mut desk = ListDesk::open("md", 2, cx);
    desk.finish_here(&["task 1"]);
    let lock = desk.path("cadet/repos/md.git/refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    desk.finish_here(&["task 2"]);
    std::fs::remove_file(&lock).unwrap();

    let (_, details) = desk.asked_by_undo();
    assert!(
        details.starts_with("Reason: the last change (MD-2 -> done, "),
        "{details}"
    );
    assert!(details.contains("“MD-1 -> done”"), "{details}");
    assert!(details.contains("No other text is lost."), "{details}");
    desk.press("cmd-enter");
    assert_eq!(desk.done(), ["task 2"]);
}

#[gpui::test]
fn an_adoption_after_the_last_change_here_does_not_make_undo_ask(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 1, cx);
    desk.finish_here(&["task 1"]);
    let loose = "---\ntitle: loose\nstate: todo\n---\n";
    std::fs::write(desk.path("md/loose.md"), loose).unwrap();
    desk.act(|w, _, cx| w.request_adopt_pending("md".into(), cx));
    desk.settle();
    assert_eq!(desk.titles(), ["loose", "task 1"]);

    desk.press("cmd-z");
    assert_eq!(desk.question(), None);
    assert_eq!(desk.states(), ["todo", "todo"]);
}

#[cfg(unix)]
#[gpui::test]
fn an_undo_whose_list_cannot_be_read_afterwards_is_still_reported_as_done(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let mut desk = ListDesk::open("md", 2, cx);
    desk.finish_here(&["task 1", "task 2"]);
    let folder = desk.path("md");
    let hook = desk.path("cadet/repos/md.git/hooks/reference-transaction");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" != committed ] || chmod 000 '{}'\n",
        folder.display()
    );
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, script).unwrap();
    let allow = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    allow(&hook, 0o755);
    desk.press("cmd-z");
    allow(&folder, 0o755);
    std::fs::remove_file(&hook).unwrap();

    let told = desk.toast();
    let done = "Took back “MD-2 -> done”. MD-2 “task 2” has state “todo” again. The list could not";
    assert!(told.starts_with(done), "{told}");
    assert_eq!(desk.done(), ["task 1"]);
    desk.press("cmd-z");
    assert_eq!(desk.states(), ["todo", "todo"]);
}

#[gpui::test]
fn undo_still_asks_about_a_change_here_that_was_not_recorded_after_a_later_one_is_taken_back(
    cx: &mut TestAppContext,
) {
    let mut desk = ListDesk::open("md", 3, cx);
    desk.finish_here(&["task 1"]);
    let lock = desk.path("cadet/repos/md.git/refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    desk.finish_here(&["task 2"]);
    std::fs::remove_file(&lock).unwrap();
    desk.move_elsewhere("task 3", "doing");

    let (_, details) = desk.asked_by_undo();
    assert!(details.contains("“MD-3 -> doing”"), "{details}");
    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["done", "done", "todo"]);

    let (_, details) = desk.asked_by_undo();
    let reason = "Reason: the last change (MD-2 -> done, ";
    assert!(details.starts_with(reason), "{details}");
    assert!(details.contains("“MD-1 -> done”"), "{details}");
}

#[gpui::test]
fn undo_asks_again_when_a_file_is_edited_while_it_asks(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 1, cx);
    desk.finish_here(&["task 1"]);
    let file = desk.path("md/task-1.md");
    let first = std::fs::read_to_string(&file).unwrap() + "first\n";
    std::fs::write(&file, &first).unwrap();
    desk.asked_by_undo();

    let second = first + "second\n";
    std::fs::write(&file, &second).unwrap();
    desk.press("cmd-enter");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), second);
    let (headline, _) = desk.question().expect("another question");
    assert_eq!(headline, "Undo in Markdown would not be clean");

    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["todo"]);
}

#[gpui::test]
fn undo_asks_again_when_another_change_goes_unrecorded_while_it_asks(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 3, cx);
    desk.finish_here(&["task 1"]);
    let lock = desk.path("cadet/repos/md.git/refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    desk.finish_here(&["task 2"]);
    std::fs::remove_file(&lock).unwrap();
    let (_, details) = desk.asked_by_undo();
    assert!(details.contains("(MD-2 -> done, "), "{details}");

    std::fs::write(&lock, "").unwrap();
    desk.move_unseen("task 3", "doing");
    std::fs::remove_file(&lock).unwrap();
    desk.press("cmd-enter");
    assert_eq!(desk.states(), ["done", "done", "doing"]);
    let (_, details) = desk.question().expect("another question");
    assert!(details.contains("(MD-3 -> doing, "), "{details}");
}

#[gpui::test]
fn undo_refuses_priority_the_project_no_longer_has_until_confirmed(cx: &mut TestAppContext) {
    let mut desk = ListDesk::open("md", 1, cx);
    let cfg_path = desk.path("md/project.toml");
    let base_cfg = std::fs::read_to_string(&cfg_path).unwrap();
    std::fs::write(
        &cfg_path,
        format!(
            "{base_cfg}\n[priorities]\nvalues = [\"max\", \"high\", \"normal\", \"low\"]\ndefault = \"normal\"\n"
        ),
    )
    .unwrap();
    let uid = desk.uid("task 1");
    desk.service
        .change_task(
            "md",
            &uid,
            cadet_app::TaskChanges {
                priority: Some(cadet_core::Priority::from("max")),
                ..Default::default()
            },
            &cadet_desktop::service::TagChange::default(),
            test_today(),
        )
        .unwrap();
    desk.service
        .change_task(
            "md",
            &uid,
            cadet_app::TaskChanges {
                priority: Some(cadet_core::Priority::from("high")),
                ..Default::default()
            },
            &cadet_desktop::service::TagChange::default(),
            test_today(),
        )
        .unwrap();
    std::fs::write(&cfg_path, &base_cfg).unwrap();
    desk.refresh();

    let (headline, details) = desk.asked_by_undo();
    assert_eq!(headline, "Undo in Markdown would not be clean");
    assert!(
        details.starts_with(
            "Reason: undo would give MD-1 the priority `max`, which this project does not have."
        ),
        "{details}"
    );
    assert!(
        details.contains("Afterwards: MD-1 “task 1” has priority “max” again."),
        "{details}"
    );
    assert!(details.contains("No other text is lost."), "{details}");

    let file = desk.path("md/task-1.md");
    desk.press("escape");
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("priority: high\n")
    );

    desk.asked_by_undo();
    desk.press("cmd-enter");
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .contains("priority: max\n")
    );
}
