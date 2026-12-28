#[allow(dead_code)]
mod support;

use cadet_app::TaskChanges;
use cadet_core::FieldValue;
use cadet_desktop::service::{CadetService, CreateDraft, TagChange, TaskRef};
use cadet_desktop::shortcuts::WindowCommand;
use cadet_desktop::state::NavTarget;
use cadet_desktop::views::detail::CustomFieldEditor;
use cadet_desktop::views::leave::{Leave, LeaveStep};
use cadet_desktop::window::CadetWindow;
use gpui::{Context, Focusable as _, Modifiers, TestAppContext, VisualContext as _, point, px};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use support::desk::{Desk, WORK, draft, form, today};
use support::preferences::Preferences;
use support::{Machines, Mode, TOKEN};

const OWN: &str = "own";
const CLOSE: &str = "secondary-w";
const QUIT: &str = "secondary-q";
const DROP: &str = "secondary-d";
// Longer than the app waits before it says that it is waiting.
const GRACE: Duration = Duration::from_secs(1);

struct App {
    machines: Machines,
    service: CadetService,
    desk: Desk,
}

impl App {
    fn open(cx: &mut TestAppContext) -> Self {
        Self::start(Machines::new(), cx)
    }

    fn with_source(cx: &mut TestAppContext) -> Self {
        let machines = Machines::legacy();
        let service = CadetService::new(machines.mac());
        service.save_source(form(&machines), &|_| {}).unwrap();
        service
            .create_task(WORK, draft("on the studio"), today())
            .unwrap();
        let mut app = Self::start(machines, cx);
        app.desk.wait_synced();
        app
    }

    fn start(machines: Machines, cx: &mut TestAppContext) -> Self {
        let config = machines.root().join("own/project.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        let field = "\n[[fields]]\nname = \"note\"\ntype = \"str\"\n";
        std::fs::write(&config, text + field).unwrap();
        let service = CadetService::new(machines.mac());
        let written = CreateDraft {
            title: "as it was".into(),
            body: "first line".into(),
            fields: [("note".to_string(), FieldValue::Str("noted".into()))].into(),
            ..Default::default()
        };
        service.create_task(OWN, written, today()).unwrap();
        let desk = Desk::open_app(&machines, cx);
        Self {
            machines,
            service,
            desk,
        }
    }

    fn open_own_task(&mut self) -> TaskRef {
        let task = self.desk.task(OWN, "as it was");
        self.desk.open_task(&task);
        task
    }

    fn type_body(&mut self, text: &str) {
        self.desk.act(|w, window, cx| {
            w.set_detail_body_editing(true, window, cx);
            let body = w.detail_editor().unwrap().body_textarea.clone();
            body.update(cx, |body, cx| body.focus(window, cx));
        });
        self.desk.keys("secondary-a");
        self.desk.cx.simulate_input(text);
        self.desk.cx.run_until_parked();
    }

    fn type_note(&mut self, text: &str) {
        self.desk.act(|w, window, cx| {
            let CustomFieldEditor::Input { input, .. } =
                &w.detail_editor().unwrap().custom_fields["note"]
            else {
                panic!("a text field");
            };
            let focus = input.focus_handle(cx);
            focus.focus(window, cx);
        });
        self.desk.keys("secondary-a");
        self.desk.cx.simulate_input(text);
        self.desk.cx.run_until_parked();
    }

    fn type_new_task(&mut self, title: &str) {
        self.desk
            .act(|w, window, cx| w.open_quick_create(window, cx));
        self.desk.cx.simulate_input(title);
        self.desk.cx.run_until_parked();
    }

    fn form_asks(&self) -> bool {
        self.desk.view.read_with(&self.desk.cx, |w, cx| {
            w.quick_create_view()
                .is_some_and(|view| view.read(cx).question().is_some())
        })
    }

    fn new_task_title(&self) -> String {
        self.desk.view.read_with(&self.desk.cx, |w, cx| {
            let view = w.quick_create_view().expect("the form to be open");
            let title = view.read(cx).title_input().read(cx).value();
            title.to_string()
        })
    }

    fn stored(&self, title: &str) -> Option<cadet_core::Task> {
        let project = self.service.load_project(OWN, today()).unwrap();
        let row = project
            .tasks
            .iter()
            .find(|row| row.summary.title == title)?;
        let detail = self
            .service
            .load_task_detail(OWN, &row.summary.uid)
            .unwrap();
        Some(detail.task)
    }

    // As another program would, unseen by the app.
    fn write_elsewhere(
        &self,
        project: &str,
        task: &TaskRef,
        change: impl FnOnce(&mut TaskChanges),
    ) {
        let detail = self.service.load_task_detail(project, &task.uid).unwrap();
        let mut changes = TaskChanges::default();
        change(&mut changes);
        self.service
            .update_task(project, &task.uid, &detail.revision, changes, today())
            .unwrap();
    }

    fn has_source(&self) -> bool {
        let workspace = self.service.load_workspace(today());
        workspace.sources.iter().any(|s| s.name == "studio")
    }

    // Until the server has the request that `act` causes.
    fn act_until_asked(&mut self, act: impl FnOnce(&mut CadetWindow, &mut Context<CadetWindow>)) {
        let requests = Arc::clone(&self.machines.requests);
        let before = requests.load(Ordering::SeqCst);
        self.desk.act(|w, _, cx| act(w, cx));
        self.desk
            .wait("the request", |_| requests.load(Ordering::SeqCst) > before);
    }

    fn cancel_a_source_while_it_connects(&mut self) {
        self.machines.set_mode(Mode::Held);
        let form = form(&self.machines);
        let connecting = Rc::new(RefCell::new(None));
        let sent = Rc::clone(&connecting);
        self.act_until_asked(move |w, cx| {
            *sent.borrow_mut() = Some(w.request_save_source(form, cx))
        });
        assert!(connecting.borrow().as_ref().unwrap().cancel());
    }

    fn request_tag(&mut self, task: &TaskRef, tag: &str) {
        let tags = TagChange {
            add: vec![tag.into()],
            remove: Vec::new(),
        };
        let task = task.clone();
        self.desk
            .act(|w, _, cx| w.request_tag_change(task, tags, cx));
    }

    fn step(&self) -> Option<LeaveStep> {
        self.desk.view.read_with(&self.desk.cx, |w, cx| {
            w.leave_dialog()
                .map(|dialog| dialog.read(cx).step().clone())
        })
    }

    fn has_window(&self) -> bool {
        let main = self.desk.cx.window_handle();
        self.desk.cx.windows().contains(&main)
    }

    fn wait_closed(&mut self) {
        for _ in 0..4000 {
            self.desk.pass(Duration::from_millis(100));
            if !self.has_window() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the window is still open: {:?}", self.step());
    }

    fn wait_step(&mut self, what: &str, pred: impl Fn(&LeaveStep) -> bool) -> LeaveStep {
        for _ in 0..4000 {
            self.desk.pass(Duration::from_millis(100));
            if let Some(step) = self.step().filter(|step| pred(step)) {
                return step;
            }
            assert!(self.has_window(), "{what}: the window is gone");
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what}: {:?}", self.step());
    }
}

#[gpui::test]
fn nothing_is_asked_when_nothing_is_unsaved(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    assert!(app.desk.cx.simulate_close());

    app.desk.keys(CLOSE);
    assert!(!app.has_window());
}

#[gpui::test]
fn quitting_leaves_at_once_when_nothing_is_unsaved(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    app.desk.keys(QUIT);
    assert!(!app.has_window());
}

#[gpui::test]
fn the_close_button_asks_about_text_in_every_editor(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    let typing: [fn(&mut App); 4] = [
        |app| app.desk.type_title("typed title"),
        |app| app.type_body("typed body"),
        |app| app.type_note("typed note"),
        |app| {
            app.desk
                .act(|w, window, cx| w.reload_detail_from_disk(window, cx));
            app.desk
                .wait("the text to be dropped", |w| !w.detail_has_unsaved_edits());
            app.type_new_task("typed task");
        },
    ];
    for type_text in typing {
        type_text(&mut app);
        assert!(!app.desk.cx.simulate_close());
        app.desk.cx.run_until_parked();
        assert_eq!(app.step(), Some(LeaveStep::Unsaved));

        app.desk.keys("escape");
        assert_eq!(app.step(), None);
        assert!(app.has_window());
    }
}

#[gpui::test]
fn text_is_saved_before_the_window_closes(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    app.desk.type_title("typed title");
    app.type_body("typed body");
    app.type_note("typed note");

    app.desk.keys(CLOSE);
    assert_eq!(app.step(), Some(LeaveStep::Unsaved));
    app.desk.keys("enter");
    app.wait_closed();

    let task = app.stored("typed title").unwrap();
    assert_eq!(task.body, "typed body");
    assert_eq!(task.fields["note"], FieldValue::Str("typed note".into()));
}

#[gpui::test]
fn a_new_task_is_created_before_the_app_quits(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.type_new_task("typed task");

    app.desk.keys(QUIT);
    assert_eq!(app.step(), Some(LeaveStep::Unsaved));
    app.desk.keys("enter");
    app.wait_closed();

    assert!(app.stored("typed task").is_some());
}

#[gpui::test]
fn text_can_be_dropped_on_purpose(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    app.desk.type_title("typed title");

    app.desk.keys(QUIT);
    app.desk.keys(DROP);

    assert!(!app.has_window());
    assert!(app.stored("as it was").is_some());
}

#[gpui::test]
fn text_that_cannot_be_saved_keeps_the_window_open(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let task = app.open_own_task();
    app.desk.type_title("typed title");
    app.write_elsewhere(OWN, &task, |changes| changes.title = Some("theirs".into()));

    app.desk.keys(QUIT);
    app.desk.keys("enter");
    let step = app.wait_step("the refusal", |step| {
        matches!(step, LeaveStep::Failed { .. })
    });
    assert_eq!(
        step,
        LeaveStep::Failed {
            reason: "task was modified externally; reload or keep your changes".into(),
            text_kept: true,
        }
    );

    app.desk.keys("enter");
    assert_eq!(app.step(), None);
    assert_eq!(app.desk.typed_title(), "typed title");
    assert!(app.stored("theirs").is_some());
}

#[gpui::test]
fn a_form_that_is_not_complete_keeps_the_window_open(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.type_new_task("typed task");
    app.desk.keys("secondary-a backspace tab");
    app.desk.act(|w, window, cx| {
        let body = w
            .quick_create_view()
            .unwrap()
            .read(cx)
            .body_textarea()
            .clone();
        body.update(cx, |body, cx| {
            body.set_value("only a description", window, cx)
        });
    });

    app.desk.keys(CLOSE);
    app.desk.keys("enter");
    assert_eq!(
        app.step(),
        Some(LeaveStep::Failed {
            reason: "task title must not be empty".into(),
            text_kept: true,
        })
    );
    app.desk.keys("escape");
    assert!(app.desk.read(|w| w.quick_create_view().is_some()));
}

#[gpui::test]
fn asking_to_quit_overrides_asking_to_close(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    app.desk.type_title("typed title");
    app.desk.keys(CLOSE);
    let how = |app: &App| {
        app.desk.view.read_with(&app.desk.cx, |w, cx| {
            w.leave_dialog().map(|dialog| dialog.read(cx).how())
        })
    };
    assert_eq!(how(&app), Some(Leave::CloseWindow));

    app.desk.keys(QUIT);
    assert_eq!(how(&app), Some(Leave::Quit));
    app.desk.keys(CLOSE);
    assert_eq!(how(&app), Some(Leave::Quit));
}

#[gpui::test]
fn closing_preferences_leaves_the_main_window_open(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_own_task();
    app.desk.type_title("typed title");
    app.desk.act(|w, window, cx| {
        w.dispatch_window_command(WindowCommand::AddSource, Some(window), cx);
    });
    assert_eq!(app.desk.cx.windows().len(), 2);

    app.desk.keys(CLOSE);

    assert_eq!(app.desk.cx.windows().len(), 1);
    assert_eq!(app.step(), None);
    assert_eq!(app.desk.typed_title(), "typed title");
}

#[gpui::test]
fn a_change_without_an_answer_is_named_and_can_be_left_behind(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    let task = app.desk.task(WORK, "on the studio");
    app.machines.set_mode(Mode::Silent);
    app.desk.act(|w, _, cx| {
        w.request_complete_task(task.clone(), cx);
        w.request_move_task(task, "doing".into(), cx);
    });

    app.desk.keys(QUIT);
    assert!(app.has_window());
    let step = app.wait_step("the wait", |step| {
        *step
            == LeaveStep::Waiting {
                waiting: 1,
                sent: 1,
            }
    });
    assert_eq!(
        step.details(Leave::Quit),
        [
            "1 change is not sent yet. “Quit Anyway” drops it.",
            "1 change is on the way without an answer, and may or may not have been saved.",
            "Cadet quits by itself when this is done.",
        ]
    );

    app.desk.keys("escape");
    app.desk.pass(GRACE);
    assert_eq!(app.step(), None);
    assert!(app.has_window());

    app.desk.keys(QUIT);
    app.desk.pass(GRACE);
    app.desk.keys(DROP);
    assert!(!app.has_window());
}

#[gpui::test]
fn the_app_quits_by_itself_when_the_last_answer_arrives(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    let task = app.desk.task(WORK, "on the studio");
    app.machines.set_mode(Mode::Held);
    app.desk.act(|w, _, cx| w.request_complete_task(task, cx));

    app.desk.keys(QUIT);
    app.wait_step("the wait", |step| matches!(step, LeaveStep::Waiting { .. }));

    app.machines.set_mode(Mode::Serve);
    app.wait_closed();
    assert!(app.machines.work_files()[0].contains("state: done"));
}

#[gpui::test]
fn a_silent_source_does_not_hold_up_an_app_with_nothing_unsaved(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    app.machines.set_mode(Mode::Silent);
    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));

    app.desk.keys(QUIT);
    assert!(!app.has_window());
}

#[gpui::test]
fn text_for_a_source_that_is_gone_stays_in_the_window(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    let task = app.desk.task(WORK, "on the studio");
    app.desk.open_task(&task);
    app.desk.type_title("typed title");
    app.machines.stop();

    app.desk.keys(QUIT);
    app.desk.keys("enter");
    let step = app.wait_step("the failure", |step| {
        matches!(step, LeaveStep::Failed { .. })
    });
    assert!(matches!(
        step,
        LeaveStep::Failed {
            text_kept: true,
            ..
        }
    ));
    app.desk.keys("escape");
    assert_eq!(app.desk.typed_title(), "typed title");
}

#[gpui::test]
fn a_quit_that_cannot_be_asked_about_still_saves_what_was_sent(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let task = app.open_own_task();
    app.desk.act(|w, _, cx| w.request_complete_task(task, cx));

    cx.quit();

    assert_eq!(app.stored("as it was").unwrap().state, "done");
}

#[gpui::test]
fn escape_and_a_click_beside_a_filled_form_ask_before_the_text_is_dropped(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.type_new_task("typed task");
    let leave: [fn(&mut App); 2] = [
        |app| app.desk.keys("escape"),
        |app| {
            app.desk
                .cx
                .simulate_click(point(px(5.), px(400.)), Modifiers::none());
            app.desk.cx.run_until_parked();
        },
    ];
    for leave in leave {
        leave(&mut app);
        assert!(app.form_asks());
        app.desk.keys("escape");
        assert!(!app.form_asks());
        assert_eq!(app.new_task_title(), "typed task");
    }

    app.desk.keys("escape");
    app.desk.keys(DROP);
    assert!(app.desk.read(|w| w.quick_create_view().is_none()));
}

#[gpui::test]
fn the_question_of_a_filled_form_can_create_the_task(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.type_new_task("typed task");

    app.desk.keys("escape enter");
    app.desk.wait("the form to close", |w| {
        w.quick_create_view().is_none() && w.active_requests() == 0
    });

    assert!(app.stored("typed task").is_some());
}

#[gpui::test]
fn an_empty_form_closes_at_once(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));

    app.desk.keys("escape");
    app.desk
        .wait("the form to close", |w| w.quick_create_view().is_none());
}

#[gpui::test]
fn a_form_stays_until_its_task_is_created_or_refused(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    app.desk
        .act(|w, window, cx| w.select_nav(NavTarget::Project(WORK.into()), window, cx));
    app.type_new_task("typed task");
    app.machines.set_mode(Mode::Held);
    app.desk.keys("secondary-enter");
    app.desk.keys("escape");
    assert_eq!(app.new_task_title(), "typed task");

    app.machines.set_mode(Mode::Reject);
    app.desk.wait("the refusal", |w| w.active_requests() == 0);
    assert_eq!(app.new_task_title(), "typed task");
}

#[gpui::test]
fn the_app_quits_after_a_source_was_removed(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    app.machines.set_mode(Mode::Held);
    app.act_until_asked(|w, cx| w.request_refresh_project(WORK, cx));
    app.desk
        .act(|w, _, cx| w.request_remove_source("studio".into(), cx));

    app.desk.keys(QUIT);
    app.wait_step("the wait", |step| matches!(step, LeaveStep::Waiting { .. }));
    app.machines.set_mode(Mode::Serve);
    app.wait_closed();

    assert!(!app.has_source());
}

#[gpui::test]
fn the_app_quits_after_a_source_was_connected(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.machines.set_mode(Mode::Held);
    let form = form(&app.machines);
    app.desk.act(|w, _, cx| {
        w.request_save_source(form, cx);
    });

    app.desk.keys(QUIT);
    app.wait_step("the wait", |step| matches!(step, LeaveStep::Waiting { .. }));
    app.machines.set_mode(Mode::Serve);
    app.wait_closed();

    assert!(app.has_source());
}

#[gpui::test]
fn a_source_that_was_cancelled_does_not_hold_up_quitting(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.cancel_a_source_while_it_connects();

    app.desk.keys(QUIT);
    assert!(!app.has_window());
}

#[gpui::test]
fn a_change_after_a_cancelled_source_is_still_waited_for(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let task = app.open_own_task();
    app.cancel_a_source_while_it_connects();
    app.machines.set_mode(Mode::Serve);
    app.desk.wait("the answer", |w| w.active_requests() == 0);
    let lock = cadet_registry::lock_project(&app.machines.mac(), OWN, |_| {}).unwrap();
    app.desk.act(|w, _, cx| w.request_complete_task(task, cx));

    app.desk.keys(QUIT);
    app.wait_step("the wait", |step| matches!(step, LeaveStep::Waiting { .. }));
    drop(lock);
    app.wait_closed();

    assert_eq!(app.stored("as it was").unwrap().state, "done");
}

#[gpui::test]
fn a_source_typed_in_preferences_is_saved_before_the_app_quits(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let mut prefs = Preferences::open(&mut app.desk, cx, WindowCommand::AddSource);
    prefs.type_text("studio");

    prefs.keys(QUIT);
    app.desk.cx.run_until_parked();
    assert_eq!(app.step(), Some(LeaveStep::Unsaved));
    app.desk.keys("enter");
    let step = app.wait_step("the refusal", |step| {
        matches!(step, LeaveStep::Failed { .. })
    });
    assert_eq!(
        step.details(Leave::Quit),
        [
            "The source in Preferences was not saved: Enter the address of its server.",
            "Your text is still in the window.",
        ]
    );
    app.desk.keys("escape");

    prefs.keys("tab");
    prefs.type_text(&app.machines.url());
    prefs.keys("tab tab");
    prefs.type_text(TOKEN);
    prefs.keys(QUIT);
    app.desk.cx.run_until_parked();
    app.desk.keys("enter");
    app.wait_closed();

    assert!(app.has_source());
}

#[gpui::test]
fn a_source_the_server_rejects_stays_in_preferences(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let mut prefs = Preferences::open(&mut app.desk, cx, WindowCommand::AddSource);
    prefs.type_text("studio");
    prefs.keys("tab");
    prefs.type_text(&app.machines.url());
    prefs.keys("tab tab");
    prefs.type_text("not-the-token");

    app.desk.keys(QUIT);
    app.desk.keys("enter");
    app.wait_step("the refusal", |step| {
        matches!(
            step,
            LeaveStep::Failed {
                text_kept: true,
                ..
            }
        )
    });
    assert_eq!(
        prefs.form_error().unwrap(),
        "The server rejected this token."
    );
}

#[gpui::test]
fn preferences_opened_on_a_source_hold_nothing_up_until_something_is_typed(
    cx: &mut TestAppContext,
) {
    let mut app = App::with_source(cx);
    let mut prefs = Preferences::open(&mut app.desk, cx, WindowCommand::AddSource);
    let view = prefs.view.clone();
    prefs.cx.update(|window, cx| {
        view.update(cx, |view, cx| view.open_source("studio", window, cx));
    });
    assert!(prefs.is_editing());

    prefs.type_text("new token");
    app.desk.keys(QUIT);
    assert_eq!(app.step(), Some(LeaveStep::Unsaved));
    app.desk.keys("escape");
    prefs.keys("secondary-a backspace");
    app.desk.keys(QUIT);
    assert!(!app.has_window());
}

#[gpui::test]
fn text_saved_after_other_changes_waits_for_their_answers(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    let task = app.desk.task(WORK, "on the studio");
    app.desk.open_task(&task);
    app.desk.wait("the page", |w| w.active_requests() == 0);
    app.desk.type_title("typed title");
    app.type_body("typed body");
    app.machines.set_mode(Mode::Held);
    app.request_tag(&task, "mine");
    let moved = task.clone();
    app.desk
        .act(|w, _, cx| w.request_move_task(moved, "doing".into(), cx));

    app.desk.keys(CLOSE);
    app.desk.keys("enter");
    app.machines.set_mode(Mode::Serve);
    app.wait_closed();

    let stored = app.service.load_task_detail(WORK, &task.uid).unwrap().task;
    assert_eq!(
        (stored.title.as_str(), stored.body.trim()),
        ("typed title", "typed body")
    );
    assert_eq!(
        (stored.tags, stored.state.as_str()),
        (vec!["mine".to_string()], "doing")
    );
}

#[gpui::test]
fn text_that_waited_is_kept_when_someone_else_changed_the_task_meanwhile(cx: &mut TestAppContext) {
    let mut app = App::with_source(cx);
    let task = app.desk.task(WORK, "on the studio");
    app.desk.open_task(&task);
    app.desk.wait("the page", |w| w.active_requests() == 0);
    app.type_body("typed body");
    app.write_elsewhere(WORK, &task, |c| c.body = Some("theirs".into()));
    app.machines.set_mode(Mode::Held);
    app.request_tag(&task, "mine");

    app.desk.keys(CLOSE);
    app.desk.keys("enter");
    app.machines.set_mode(Mode::Serve);
    app.wait_step("the conflict", |step| {
        matches!(
            step,
            LeaveStep::Failed {
                text_kept: true,
                ..
            }
        )
    });

    let stored = app.service.load_task_detail(WORK, &task.uid).unwrap().task;
    assert_eq!(stored.body.trim(), "theirs");
    app.desk.keys("escape");
    app.desk
        .act(|w, window, cx| w.keep_mine_detail_edits(window, cx));
    app.desk.wait("the save", |w| !w.detail_has_unsaved_edits());
    let stored = app.service.load_task_detail(WORK, &task.uid).unwrap().task;
    assert_eq!(
        (stored.body.trim(), stored.tags),
        ("typed body", vec!["mine".to_string()])
    );
}
