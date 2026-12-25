mod support;

use cadet_app::TaskChanges;
use cadet_desktop::DesktopConfig;
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::{CadetService, CreateDraft, TaskRef};
use cadet_desktop::shortcuts::WindowCommand;
use cadet_desktop::state::{NavTarget, Route, SmartView};
use cadet_desktop::views::sources::SourcesView;
use cadet_desktop::window::CadetWindow;
use gpui::{
    AnyWindowHandle, AppContext as _, Entity, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    TestAppContext, VisualTestContext,
};
use gpui_component::Root;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use support::{Machines, Mode, TOKEN};

const WORK: &str = "studio/work";
const BASE: &str = "studio/base";

fn today() -> jiff::civil::Date {
    jiff::civil::date(2026, 8, 10)
}

fn form(machines: &Machines) -> SourceForm {
    SourceForm {
        name: "studio".into(),
        url: machines.url(),
        token: Some(Secret::new(TOKEN)),
        token_env: None,
        projects: None,
        replace: false,
    }
}

fn draft(title: &str) -> CreateDraft {
    CreateDraft {
        title: title.into(),
        ..Default::default()
    }
}

struct Desk {
    view: Entity<CadetWindow>,
    cx: VisualTestContext,
}

impl Desk {
    fn open(machines: &Machines, cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: machines.mac(),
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
        let handle: AnyWindowHandle = window.into();
        let mut desk = Self {
            view: slot.unwrap(),
            cx: VisualTestContext::from_window(handle, cx),
        };
        desk.wait("the local project", |w| {
            w.model().project_snapshot("own").is_some()
        });
        desk
    }

    // With the source already added and read once.
    fn with_source(machines: &Machines, cx: &mut TestAppContext) -> Self {
        let service = CadetService::new(machines.mac());
        service.save_source(form(machines), &|_| {}).unwrap();
        service
            .create_task(WORK, draft("first of work"), today())
            .unwrap();
        let mut desk = Self::open(machines, cx);
        desk.wait_synced();
        desk
    }

    fn wait(&mut self, what: &str, pred: impl Fn(&CadetWindow) -> bool) -> Duration {
        self.wait_for(what, Duration::from_secs(25), pred)
    }

    fn wait_for(
        &mut self,
        what: &str,
        limit: Duration,
        pred: impl Fn(&CadetWindow) -> bool,
    ) -> Duration {
        let started = Instant::now();
        loop {
            self.cx.run_until_parked();
            if self.view.read_with(&self.cx, |w, _| pred(w)) {
                return started.elapsed();
            }
            assert!(
                started.elapsed() < limit,
                "timed out waiting for {what}: {}",
                self.describe()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn describe(&self) -> String {
        self.read(|w| {
            let model = w.model();
            let sources: Vec<_> = model
                .sources
                .iter()
                .map(|s| (&s.source.name, s.asking, &s.problem))
                .collect();
            let projects: Vec<_> = model
                .snapshot
                .projects
                .iter()
                .map(|p| (&p.project.id, p.tasks.len(), &p.remote, &p.error))
                .collect();
            format!(
                "sources {sources:?}, projects {projects:?}, toast {:?}",
                model.transient_toast
            )
        })
    }

    fn wait_synced(&mut self) {
        self.wait("both projects to be read", |w| {
            [WORK, BASE].iter().all(|id| {
                w.model()
                    .project_snapshot(id)
                    .is_some_and(|p| p.remote.as_ref().unwrap().synced_ms.is_some())
            }) && w.model().sources.iter().all(|state| !state.asking)
        });
        self.cx.run_until_parked();
    }

    fn act(
        &mut self,
        act: impl FnOnce(&mut CadetWindow, &mut gpui::Window, &mut gpui::Context<CadetWindow>),
    ) {
        let view = self.view.clone();
        self.cx
            .update(|window, cx| view.update(cx, |w, cx| act(w, window, cx)));
        self.cx.run_until_parked();
    }

    fn read<T>(&self, read: impl Fn(&CadetWindow) -> T) -> T {
        self.view.read_with(&self.cx, |w, _| read(w))
    }

    fn task(&self, project: &str, title: &str) -> TaskRef {
        self.read(|w| find(w, project, title).unwrap_or_else(|| panic!("no task `{title}`")))
    }

    fn wait_task(&mut self, project: &str, title: &str) -> TaskRef {
        self.wait(title, |w| find(w, project, title).is_some());
        self.task(project, title)
    }

    fn open_task(&mut self, task: &TaskRef) {
        let task = task.clone();
        let uid = task.uid.clone();
        self.act(move |w, window, cx| w.push_detail(task, window, cx));
        self.wait("the task to open", |w| {
            w.detail_editor()
                .is_some_and(|editor| editor.detail.task.uid.as_str() == uid)
        });
    }

    fn type_title(&mut self, title: &str) {
        self.act(|w, window, cx| {
            let input = w.detail_editor().unwrap().title_input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        self.cx.simulate_keystrokes("cmd-a");
        self.cx.simulate_input(title);
        self.cx.run_until_parked();
    }

    fn click(&mut self, id: &str) {
        self.cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        let id: &'static str = Box::leak(id.to_string().into_boxed_str());
        let bounds = self.cx.debug_bounds(id).expect(id);
        self.cx
            .simulate_click(bounds.center(), Modifiers::default());
        self.cx.run_until_parked();
    }

    fn typed_title(&mut self) -> String {
        let view = self.view.clone();
        self.cx.update(|_, cx| {
            let input = view.read(cx).detail_editor().unwrap().title_input.clone();
            input.read(cx).value().to_string()
        })
    }

    fn pass(&mut self, time: Duration) {
        self.cx.executor().advance_clock(time);
        self.cx.run_until_parked();
    }

    fn problem(&self, project: &str) -> Option<ProblemKind> {
        self.read(|w| {
            w.model()
                .remote_problem(project)
                .map(|problem| problem.kind)
        })
    }

    fn toast(&self) -> String {
        self.read(|w| w.model().transient_toast.clone().unwrap_or_default())
    }
}

fn find(w: &CadetWindow, project: &str, title: &str) -> Option<TaskRef> {
    let project = w.model().project_snapshot(project)?;
    let row = project
        .tasks
        .iter()
        .find(|row| row.summary.title == title)?;
    Some(cadet_desktop::state::AppModel::task_ref(row))
}

fn state_of(w: &CadetWindow, project: &str, title: &str) -> Option<String> {
    let project = w.model().project_snapshot(project)?;
    project
        .tasks
        .iter()
        .find(|row| row.summary.title == title)
        .map(|row| row.summary.state.clone())
}

struct Preferences {
    view: Entity<SourcesView>,
    cx: VisualTestContext,
}

impl Preferences {
    fn open(desk: &mut Desk, cx: &mut TestAppContext, command: WindowCommand) -> Self {
        desk.act(|w, window, cx| w.dispatch_window_command(command, Some(window), cx));
        let settings = desk
            .read(|w| w.settings_view())
            .expect("Preferences to open");
        let view = settings.read_with(&desk.cx, |settings, _| settings.sources_view().clone());
        let main = desk.cx.update(|window, _| window.window_handle());
        let handle = cx
            .read(|cx| cx.windows())
            .into_iter()
            .find(|handle| *handle != main)
            .unwrap();
        Self {
            view,
            cx: VisualTestContext::from_window(handle, cx),
        }
    }

    fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.cx.run_until_parked();
    }

    // A button is clicked when the key comes up again.
    fn press_enter(&mut self) {
        let keystroke = Keystroke::parse("enter").unwrap();
        self.cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        self.cx.simulate_event(KeyUpEvent { keystroke });
        self.cx.run_until_parked();
    }

    fn type_text(&mut self, text: &str) {
        self.cx.simulate_input(text);
        self.cx.run_until_parked();
    }

    fn form_error(&self) -> Option<String> {
        self.view.read_with(&self.cx, |view, _| {
            view.editor().and_then(|editor| editor.error.clone())
        })
    }

    fn is_editing(&self) -> bool {
        self.view
            .read_with(&self.cx, |view, _| view.editor().is_some())
    }

    fn wait(&mut self, what: &str, pred: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        loop {
            self.cx.run_until_parked();
            if pred(self) {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[gpui::test]
fn a_source_is_added_repaired_and_removed_in_preferences(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::open(&machines, cx);
    let mut prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);

    prefs.type_text("studio");
    prefs.keys("tab");
    prefs.type_text(&machines.url());
    prefs.keys("enter");
    assert_eq!(
        prefs.form_error().unwrap(),
        "Enter the token of its server."
    );
    prefs.keys("tab tab");
    prefs.type_text("not-the-token");
    prefs.keys("enter");
    prefs.wait("the rejection", |p| p.form_error().is_some());
    assert_eq!(
        prefs.form_error().unwrap(),
        "The server rejected this token."
    );
    let config = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    assert!(!config.contains("studio"), "{config}");

    prefs.keys("cmd-a");
    prefs.type_text(TOKEN);
    prefs.keys("enter");
    prefs.wait("the source to be saved", |p| !p.is_editing());
    desk.wait_synced();
    assert_eq!(
        desk.read(|w| w.model().sources[0].source.config.clone())
            .unwrap()
            .url,
        machines.url()
    );
    let kept: Vec<String> = ["config.toml", "desktop.toml"]
        .iter()
        .filter_map(|name| std::fs::read_to_string(machines.mac().join(name)).ok())
        .collect();
    assert!(kept.iter().all(|text| !text.contains(TOKEN)), "{kept:?}");

    prefs.keys("tab tab tab");
    prefs.press_enter();
    prefs.keys("tab");
    prefs.press_enter();
    desk.wait("the source to go", |w| {
        w.model().sources.is_empty() && w.model().snapshot.projects.len() == 1
    });
    let config = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    assert!(!config.contains("studio"), "{config}");
    let credentials = std::fs::read_to_string(machines.mac().join("credentials.toml"));
    assert!(!credentials.unwrap_or_default().contains(TOKEN));
}

#[gpui::test]
fn a_token_goes_over_plain_http_only_when_asked_to(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::open(&machines, cx);
    let mut prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);
    prefs.type_text("away");
    prefs.keys("tab");
    prefs.type_text("http://cadet.invalid:7485");
    prefs.keys("tab tab");
    prefs.type_text(TOKEN);
    prefs.keys("enter");
    assert_eq!(
        prefs.form_error().unwrap(),
        "Press “Send Token over HTTP” if you want to go on."
    );
    assert!(desk.read(|w| w.active_requests() == 0));

    prefs.keys("tab tab tab");
    prefs.press_enter();
    prefs.wait("the unknown host to fail", |p| {
        p.form_error()
            .is_some_and(|err| err.contains("source `away` is unreachable"))
    });
    assert!(prefs.is_editing());
    assert!(!prefs.form_error().unwrap().contains(TOKEN));
    prefs.keys("shift-tab escape");
    assert!(!prefs.is_editing());
}

#[gpui::test]
fn a_variable_that_is_not_set_says_why(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    let config = machines.mac().join("config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        text.replace(
            "type = \"cadet\"",
            "type = \"cadet\"\ntoken_env = \"CADET_TEST_VARIABLE_NOT_SET\"",
        ),
    )
    .unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.wait("the missing variable", |w| {
        w.model().sources[0].problem.is_some()
    });
    assert_eq!(
        desk.read(|w| w.model().sources[0].advice()).unwrap(),
        "studio reads its token from $CADET_TEST_VARIABLE_NOT_SET, which is not set in this app. Apps opened from the Dock or Finder do not see variables set in your shell: start cadet-desktop from a terminal, or store a token instead."
    );
}

#[gpui::test]
fn nothing_can_be_changed_while_the_source_is_gone(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the stop", |w| w.model().remote_problem(WORK).is_some());

    desk.type_title("typed while it is gone");
    assert_eq!(desk.typed_title(), "first of work");
    let sent = desk.read(|w| w.active_requests());
    desk.act(|w, window, cx| w.open_state_picker(window, cx));
    desk.act(|w, window, cx| w.open_delete_confirm(None, window, cx));
    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.act(|w, _, cx| w.request_complete_task(task.clone(), cx));
    assert!(!desk.cx.update(gpui_component::WindowExt::has_active_dialog));
    assert_eq!(desk.read(|w| w.active_requests()), sent);
}

#[gpui::test]
fn the_controls_of_a_source_that_is_gone_do_nothing_until_it_is_back(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    let circle = format!("task-status-{}-{}", task.project_id, task.uid);

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the stop", |w| w.model().remote_problem(WORK).is_some());
    let toast = desk.toast();
    desk.click(&circle);
    assert_eq!(
        desk.read(|w| w.model().selected_task().cloned()),
        Some(task.clone())
    );
    desk.open_task(&task);
    desk.click("detail-delete-btn");
    assert_eq!(desk.toast(), toast);
    assert!(!desk.cx.update(gpui_component::WindowExt::has_active_dialog));

    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the restart", |w| w.model().remote_problem(WORK).is_none());
    desk.click("detail-delete-btn");
    assert!(desk.cx.update(gpui_component::WindowExt::has_active_dialog));
}

#[gpui::test]
fn work_on_a_source_reaches_the_files_it_is_served_from(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let order: Vec<String> = desk.read(|w| {
        let projects = &w.model().snapshot.projects;
        projects.iter().map(|p| p.project.id.clone()).collect()
    });
    assert_eq!(order, ["own", BASE, WORK]);

    for project in [WORK, BASE] {
        desk.act(|w, _, cx| {
            w.request_create_task(project.into(), draft("made on the mac"), cx);
        });
        let task = desk.wait_task(project, "made on the mac");
        let edited = TaskChanges {
            title: Some("edited on the mac".into()),
            ..Default::default()
        };
        desk.act(|w, _, cx| w.request_triage_update(task.clone(), edited, None, cx));
        desk.wait_task(project, "edited on the mac");
        desk.act(|w, _, cx| w.request_move_task(task.clone(), "doing".into(), cx));
        desk.wait("the move", |w| {
            state_of(w, project, "edited on the mac").as_deref() == Some("doing")
        });
        if project == WORK {
            let files = machines.work_files();
            let file = files.iter().find(|f| f.contains("edited on the mac"));
            assert!(file.unwrap().contains("state: doing"), "{file:?}");
        }
        desk.act(|w, _, cx| w.request_complete_task(task.clone(), cx));
        desk.wait("the completion", |w| {
            state_of(w, project, "edited on the mac").as_deref() == Some("done")
        });
        desk.act(|w, _, cx| {
            w.request_delete_task(task.clone(), cx);
        });
        desk.wait("the deletion", |w| {
            find(w, project, "edited on the mac").is_none()
        });
    }
    let files = machines.work_files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        desk.read(|w| w.model().smart_view_count(SmartView::Active)),
        1
    );

    desk.act(|w, _, cx| w.request_undo_project(WORK.into(), cx));
    assert_eq!(
        desk.toast(),
        "Undo is only supported for Markdown projects."
    );
}

#[gpui::test]
fn a_change_on_the_serving_side_appears_by_itself(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);

    machines.edit_work_file("first of work", "renamed on the studio");
    desk.act(|_, window, _| window.activate_window());
    desk.pass(Duration::from_secs(62));
    desk.wait_task(WORK, "renamed on the studio");
    desk.wait("the open task to follow", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.task.title == "renamed on the studio")
    });

    let studio = CadetService::new(machines.studio());
    let task = desk.task(WORK, "renamed on the studio");
    studio.delete_task("work", &task.uid, today()).unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the deleted task to close", |w| {
        w.model().route == Route::List && find(w, WORK, "renamed on the studio").is_none()
    });
}

#[gpui::test]
fn a_page_whose_task_was_deleted_on_the_server_does_not_pass_its_keys_on(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let service = CadetService::new(machines.studio());
    service
        .create_task("work", draft("second of work"), today())
        .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    let second = desk.wait_task(WORK, "second of work");
    let first = desk.task(WORK, "first of work");
    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project(WORK.into()), window, cx);
    });
    desk.open_task(&second);

    service.delete_task("work", &second.uid, today()).unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the page to close", |w| w.model().route == Route::List);
    assert_eq!(desk.toast(), "This task is no longer on its server.");
    assert!(desk.read(|w| w.model().selected_task().unwrap().is_same_task(&first)));

    desk.cx.simulate_keystrokes("x");
    assert_eq!(
        desk.toast(),
        format!(
            "{} is no longer in this list. Select a task first.",
            second.key
        )
    );
}

#[gpui::test]
fn unsaved_text_meets_a_change_from_the_server_as_a_conflict(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.type_title("typed on the mac");
    machines.edit_work_file("first of work", "renamed on the studio");

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("the conflict", |w| {
        let editor = w.detail_editor().unwrap();
        editor
            .conflict
            .as_ref()
            .is_some_and(|c| c.latest_detail.is_some())
    });
    assert_eq!(desk.typed_title(), "typed on the mac");
    assert!(machines.work_files()[0].contains("renamed on the studio"));

    desk.act(|w, window, cx| w.keep_mine_detail_edits(window, cx));
    desk.wait_task(WORK, "typed on the mac");
    assert!(machines.work_files()[0].contains("typed on the mac"));
}

#[gpui::test]
fn a_silent_source_delays_nothing_else_and_keeps_its_tasks_readable(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.type_title("typed while it was up");

    machines.set_mode(Mode::Silent);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    let asked = Instant::now();
    let mut slowest = Duration::ZERO;
    for n in 0..10 {
        let title = format!("local {n}");
        desk.act(|w, _, cx| {
            w.request_create_task("own".into(), draft(&title), cx);
        });
        slowest = slowest.max(desk.wait(&title, |w| find(w, "own", &title).is_some()));
    }
    assert!(desk.read(|w| w.model().sources[0].asking));
    println!("slowest local create while a source is silent: {slowest:?}");
    assert!(slowest < Duration::from_secs(3), "{slowest:?}");

    desk.wait("the source to count as unreachable", |w| {
        w.model().remote_problem(WORK).is_some()
    });
    println!("called unreachable after {:?}", asked.elapsed());
    assert_eq!(desk.problem(WORK), Some(ProblemKind::Unreachable));
    assert_eq!(desk.problem(BASE), Some(ProblemKind::Unreachable));
    assert!(desk.read(|w| find(w, WORK, "first of work").is_some()));
    assert!(desk.read(|w| {
        let project = w.model().project_snapshot(WORK).unwrap();
        project.remote.as_ref().unwrap().synced_ms.is_some()
    }));

    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    assert_eq!(
        desk.toast(),
        "studio is unreachable. Editing is off until it answers."
    );
    assert_eq!(desk.typed_title(), "typed while it was up");

    machines.set_mode(Mode::Serve);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the source to answer again", |w| {
        w.model().remote_problem(WORK).is_none()
    });
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait_task(WORK, "typed while it was up");
}

#[gpui::test]
fn a_stopped_source_and_a_rejected_token_are_told_apart(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);

    machines.set_mode(Mode::Reject);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the rejection", |w| {
        w.model().remote_problem(WORK).is_some()
    });
    assert_eq!(desk.problem(WORK), Some(ProblemKind::TokenRejected));
    assert_eq!(
        desk.read(|w| w.model().edit_block(WORK)).unwrap(),
        "studio rejected its token. Give it a new one."
    );

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the stop", |w| {
        w.model()
            .remote_problem(WORK)
            .is_some_and(|p| p.kind == ProblemKind::Unreachable)
    });

    machines.set_mode(Mode::Serve);
    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the restart", |w| w.model().remote_problem(WORK).is_none());
}

#[gpui::test]
fn the_last_known_tasks_are_drawn_before_the_source_answers(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    service
        .create_task(WORK, draft("first of work"), today())
        .unwrap();
    machines.set_mode(Mode::Silent);
    let started = Instant::now();
    let desk = Desk::open(&machines, cx);
    let drawn = started.elapsed();
    desk.task(WORK, "first of work");
    assert!(desk.read(|w| w.model().sources[0].asking));
    println!("drawn from the last known state after {drawn:?}");
    assert!(drawn < Duration::from_secs(3), "{drawn:?}");
}

#[gpui::test]
fn text_survives_a_save_that_did_not_arrive(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.type_title("saved too late");
    machines.stop();
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait("the save to fail", |w| {
        w.model().remote_problem(WORK).is_some() && w.detail_editor().unwrap().title_dirty
    });
    assert_eq!(desk.typed_title(), "saved too late");

    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the restart", |w| w.model().remote_problem(WORK).is_none());
    assert_eq!(desk.typed_title(), "saved too late");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait_task(WORK, "saved too late");
    assert!(machines.work_files()[0].contains("saved too late"));
}

#[gpui::test]
fn one_project_that_is_not_available_leaves_the_others_editable(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    machines.set_mode(Mode::WorkBusy);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the project to be marked", |w| {
        w.model().remote_problem(WORK).is_some()
    });
    assert_eq!(desk.problem(WORK), Some(ProblemKind::ProjectUnavailable));
    assert_eq!(desk.problem(BASE), None);
    assert!(desk.read(|w| w.model().sources[0].problem.is_none()));

    desk.act(|w, _, cx| {
        w.request_create_task(BASE.into(), draft("still editable"), cx);
    });
    desk.wait_task(BASE, "still editable");
}

#[gpui::test]
fn a_create_without_an_answer_is_sent_once(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let before = machines.creates.load(Ordering::SeqCst);
    machines.set_mode(Mode::CreateUnanswered);
    desk.act(|w, _, cx| {
        w.request_create_task(WORK.into(), draft("answer lost"), cx);
    });
    desk.wait_for("the failure", Duration::from_secs(45), |w| {
        w.model().transient_toast.is_some()
    });
    assert!(
        desk.toast().contains("may or may not have been saved"),
        "{}",
        desk.toast()
    );

    machines.set_mode(Mode::Serve);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait_task(WORK, "answer lost");
    assert_eq!(machines.creates.load(Ordering::SeqCst), before + 1);
    let landed = machines.work_files();
    assert_eq!(
        landed.iter().filter(|f| f.contains("answer lost")).count(),
        1
    );
}

#[gpui::test]
fn settings_changed_outside_the_app_show_up(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::open(&machines, cx);
    assert!(desk.read(|w| w.model().sources.is_empty()));

    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    service
        .create_task(WORK, draft("first of work"), today())
        .unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait_synced();
    let task = desk.task(WORK, "first of work");

    let config = machines.mac().join("config.toml");
    let good = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, "[sources.studio\n").unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the broken file", |w| {
        w.model().snapshot.registry_error.is_some()
    });
    assert_eq!(desk.read(|w| w.model().snapshot.projects.len()), 3);

    std::fs::write(&config, good.replace("type = \"cadet\"", "type = \"odd\"")).unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the bad source", |w| {
        w.model()
            .remote_problem(WORK)
            .is_some_and(|p| p.kind == ProblemKind::Config)
    });
    assert!(desk.read(|w| find(w, WORK, "first of work").is_some()));

    std::fs::write(&config, &good).unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the repaired source", |w| {
        w.model().snapshot.registry_error.is_none() && w.model().remote_problem(WORK).is_none()
    });

    desk.open_task(&task);
    desk.type_title("not saved yet");
    service.remove_source("studio").unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the removal", |w| w.model().sources.is_empty());
    assert_eq!(desk.typed_title(), "not saved yet");
    assert!(desk.read(|w| w.model().edit_block(WORK)).is_some());

    desk.act(|w, window, cx| w.discard_detail_title(window, cx));
    desk.act(|w, window, cx| w.pop_detail(window, cx));
    desk.wait("the project to go", |w| {
        w.model().project_snapshot(WORK).is_none()
    });
}

#[gpui::test]
fn a_remote_project_with_its_own_entry_works_too(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.mac().join("config.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str(&format!(
        "\n[projects.legacy]\nbackend = \"remote\"\nurl = \"{}\"\nremote_project = \"work\"\n",
        machines.url()
    ));
    std::fs::write(&config, text).unwrap();
    std::fs::write(
        machines.mac().join("credentials.toml"),
        format!("[projects.legacy]\ntoken = \"{TOKEN}\"\n"),
    )
    .unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.wait("the project to be read", |w| {
        w.model()
            .project_snapshot("legacy")
            .is_some_and(|p| p.config.is_some())
    });
    desk.act(|w, _, cx| {
        w.request_create_task("legacy".into(), draft("through the old entry"), cx);
    });
    desk.wait_task("legacy", "through the old entry");
    assert!(machines.work_files()[0].contains("through the old entry"));

    machines.set_mode(Mode::Reject);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the rejection", |w| {
        w.model()
            .remote_problem("legacy")
            .is_some_and(|p| p.kind == ProblemKind::TokenRejected)
    });
    assert!(desk.read(|w| find(w, "legacy", "through the old entry").is_some()));
}
