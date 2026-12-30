use crate::support::desk::{Desk, WORK, form, state_of, today};
use crate::support::preferences::Preferences;
use crate::support::{Machines, Mode};
use cadet_desktop::service::{CadetService, CreateDraft, TaskRef};
use cadet_desktop::shortcuts::WindowCommand;
use cadet_desktop::state::Route;
use cadet_desktop::views::leave::LeaveStep;
use gpui::{Focusable as _, Keystroke, TestAppContext};
use gpui_component::WindowExt as _;
use std::time::Duration;

const OWN: &str = "own";
const CLOSE: &str = "secondary-w";

struct App {
    machines: Machines,
    desk: Desk,
}

impl App {
    fn open(cx: &mut TestAppContext) -> Self {
        let machines = Machines::new();
        let service = CadetService::new(machines.mac());
        service
            .create_task(
                OWN,
                CreateDraft {
                    title: "local task".into(),
                    body: "hello world".into(),
                    due: Some("2027-03-01".into()),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let desk = Desk::open_app(&machines, cx);
        Self { machines, desk }
    }

    fn with_remote(cx: &mut TestAppContext) -> Self {
        Self::with_remote_required_field(cx, false)
    }

    fn with_remote_required_field(cx: &mut TestAppContext, required_field: bool) -> Self {
        Self::with_remote_machine(cx, Machines::new(), required_field)
    }

    fn with_direct_remote(cx: &mut TestAppContext, required_field: bool) -> Self {
        Self::with_remote_machine(cx, Machines::legacy(), required_field)
    }

    fn with_remote_machine(
        cx: &mut TestAppContext,
        machines: Machines,
        required_field: bool,
    ) -> Self {
        if required_field {
            let work_cfg = machines.root().join("work/project.toml");
            let text = std::fs::read_to_string(&work_cfg).unwrap();
            let extra = "\n[[fields]]\nname = \"owner\"\ntype = \"str\"\nrequired = true\n";
            std::fs::write(&work_cfg, text + extra).unwrap();
        }
        let service = CadetService::new(machines.mac());
        service.save_source(form(&machines), &|_| {}).unwrap();
        let mut fields = std::collections::BTreeMap::new();
        if required_field {
            fields.insert(
                "owner".to_string(),
                cadet_core::FieldValue::Str("alice".into()),
            );
        }
        service
            .create_task(
                WORK,
                CreateDraft {
                    title: "remote task".into(),
                    body: "initial body".into(),
                    fields,
                    ..Default::default()
                },
                today(),
            )
            .unwrap();
        let mut desk = Desk::open_app(&machines, cx);
        desk.wait_synced();
        Self { machines, desk }
    }

    fn open_task(&mut self, project: &str, title: &str) -> TaskRef {
        let task = self.desk.task(project, title);
        self.desk.open_task(&task);
        task
    }

    fn enter_body_edit(&mut self) {
        self.desk
            .act(|w, window, cx| w.set_detail_body_editing(true, window, cx));
    }

    fn body_value(&self) -> String {
        self.desk.view.read_with(&self.desk.cx, |w, cx| {
            w.detail_editor()
                .expect("detail editor")
                .body_textarea
                .read(cx)
                .value()
                .to_string()
        })
    }

    fn body_editing(&self) -> bool {
        self.desk.read(|w| {
            w.detail_editor()
                .is_some_and(|editor| editor.body_editing())
        })
    }

    fn body_focused(&mut self) -> bool {
        let view = self.desk.view.clone();
        self.desk.cx.update(|window, cx| {
            view.read(cx).detail_editor().is_some_and(|editor| {
                editor
                    .body_textarea
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            })
        })
    }

    fn title_focused(&mut self) -> bool {
        let view = self.desk.view.clone();
        self.desk.cx.update(|window, cx| {
            view.read(cx).detail_editor().is_some_and(|editor| {
                editor
                    .title_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            })
        })
    }

    fn due_of(&self, project: &str, title: &str) -> Option<String> {
        self.desk.read(|w| {
            w.model()
                .project_snapshot(project)?
                .tasks
                .iter()
                .find(|row| row.summary.title == title)?
                .summary
                .due
                .clone()
        })
    }

    fn dispatch_cmd_k(&mut self) {
        let handle = self.desk.cx.update(|window, _| window.window_handle());
        self.desk
            .cx
            .dispatch_keystroke(handle, Keystroke::parse("cmd-k").unwrap());
        self.desk.cx.run_until_parked();
    }

    fn type_text(&mut self, text: &str) {
        self.desk.cx.simulate_input(text);
        self.desk.cx.run_until_parked();
    }

    fn has_dialog(&mut self) -> bool {
        self.desk
            .cx
            .update(|window, cx| window.has_active_dialog(cx))
    }
}

#[gpui::test]
fn body_edit_keeps_keyboard_after_palette_escape(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    app.enter_body_edit();
    app.desk.keys("right right");

    app.dispatch_cmd_k();
    assert!(
        app.desk
            .read(|w| w.shortcuts().active_palette_view().is_some())
    );

    app.desk.keys("escape");
    assert!(
        app.desk
            .read(|w| w.shortcuts().active_palette_view().is_none())
    );
    assert!(app.body_editing(), "body edit mode must stay open");
    assert!(
        app.body_focused(),
        "body editor must regain focus after palette Escape"
    );

    app.desk.keys("x");
    assert_eq!(app.body_value(), "hexllo world");
    assert_eq!(
        app.desk.read(|w| state_of(w, OWN, "local task")),
        Some("todo".to_string()),
        "typing x must not complete the task"
    );
}

#[gpui::test]
fn body_edit_keeps_keyboard_after_palette_dialog_closes(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    app.enter_body_edit();
    app.desk.keys("right right");

    app.dispatch_cmd_k();
    assert!(
        app.desk
            .read(|w| w.shortcuts().active_palette_view().is_some())
    );
    app.type_text("Set Due Date");
    app.desk.keys("enter");
    app.desk.wait("due picker dialog to open", |w| {
        w.shortcuts().active_palette_view().is_none()
    });
    assert!(app.has_dialog(), "due picker dialog should be open");

    app.desk.keys("escape");
    assert!(
        !app.has_dialog(),
        "due picker dialog should close on Escape"
    );
    assert!(app.body_editing(), "body edit mode must stay open");
    assert!(
        app.body_focused(),
        "body editor must regain focus after dialog opened from palette closes"
    );

    app.desk.keys("x");
    assert_eq!(app.body_value(), "hexllo world");
    assert_eq!(
        app.desk.read(|w| state_of(w, OWN, "local task")),
        Some("todo".to_string())
    );
}

#[gpui::test]
fn body_edit_drops_keyboard_when_palette_leaves_page_or_edit_mode(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    app.enter_body_edit();

    app.dispatch_cmd_k();
    app.type_text("Back to List");
    app.desk.keys("enter");
    app.desk.wait("edit mode to exit", |w| {
        w.detail_editor().is_some_and(|e| !e.body_editing())
    });
    assert!(!app.body_focused());

    app.enter_body_edit();
    assert!(app.body_focused());
    app.dispatch_cmd_k();
    app.type_text("Go to All Tasks");
    app.desk.keys("enter");
    app.desk
        .wait("return to task list", |w| w.model().route == Route::List);
    assert!(!app.body_editing());
    assert!(!app.body_focused());
}

#[gpui::test]
fn body_edit_keeps_keyboard_during_slow_save_and_releases_on_success(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, false);
    app.open_task(WORK, "remote task");
    app.enter_body_edit();
    app.type_text("edited ");

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");
    assert!(app.body_editing(), "slow save must keep edit mode open");
    assert!(app.body_focused(), "slow save must keep keyboard in editor");

    app.desk.keys("x");
    assert_eq!(app.body_value(), "edited xinitial body");
    assert_eq!(
        app.desk.read(|w| state_of(w, WORK, "remote task")),
        Some("todo".to_string()),
        "typing x during slow save must not complete the task"
    );

    app.machines.set_mode(Mode::Serve);
    app.desk
        .wait("slow save to finish", |w| w.active_requests() == 0);
    app.desk.keys("cmd-enter");
    app.desk
        .wait("second save to finish and exit edit mode", |w| {
            w.active_requests() == 0 && w.detail_editor().is_some_and(|e| !e.body_editing())
        });
    assert!(
        !app.body_focused(),
        "focus must leave body editor once save succeeds and exits edit mode"
    );
}

#[gpui::test]
fn body_edit_queued_save_exits_and_persists_while_network_is_held(cx: &mut TestAppContext) {
    let mut app = App::with_remote(cx);
    let task = app.open_task(WORK, "remote task");
    app.enter_body_edit();
    app.type_text("queued ");

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");
    app.desk
        .wait("queued save to finish locally and exit edit mode", |w| {
            w.active_requests() == 0 && w.detail_editor().is_some_and(|e| !e.body_editing())
        });
    assert!(
        !app.body_focused(),
        "focus must leave body editor once queued save exits edit mode"
    );
    assert_eq!(app.body_value(), "queued initial body");
    assert!(app.desk.read(|w| {
        w.model()
            .project_snapshot(WORK)
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| r.queue.waiting(&task.uid))
    }));

    app.machines.set_mode(Mode::Serve);
    app.desk.wait("queued save to reach server", |w| {
        w.model()
            .project_snapshot(WORK)
            .and_then(|p| p.remote.as_ref())
            .is_some_and(|r| !r.queue.waiting(&task.uid))
    });
    let stored = CadetService::new(app.machines.studio())
        .load_task_detail("work", &task.uid)
        .unwrap()
        .task;
    assert_eq!(stored.body.trim(), "queued initial body");
}

#[gpui::test]
fn body_edit_keeps_keyboard_and_text_when_save_fails(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, false);
    app.open_task(WORK, "remote task");
    app.enter_body_edit();
    app.type_text("failed ");

    app.machines.set_mode(Mode::WorkBusy);
    app.desk.keys("cmd-enter");
    app.desk
        .wait("failing save to settle", |w| w.active_requests() == 0);

    assert!(app.body_editing(), "failed save must keep edit mode open");
    assert!(
        app.body_focused(),
        "failed save must keep keyboard in editor"
    );

    app.desk.keys("x");
    assert_eq!(app.body_value(), "failed xinitial body");
    assert_eq!(
        app.desk.read(|w| state_of(w, WORK, "remote task")),
        Some("todo".to_string()),
        "typing x after failed save must not complete the task"
    );
}

#[gpui::test]
fn body_edit_keeps_keyboard_with_preferences_open(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let _prefs = Preferences::open(&mut app.desk, cx, WindowCommand::AddSource);
    app.open_task(OWN, "local task");
    app.enter_body_edit();
    app.desk.keys("right right");

    app.dispatch_cmd_k();
    app.desk.keys("escape");

    assert!(app.body_editing());
    assert!(
        app.body_focused(),
        "body editor must regain focus even with Preferences open"
    );
    app.desk.keys("x");
    assert_eq!(app.body_value(), "hexllo world");
    assert_eq!(
        app.desk.read(|w| state_of(w, OWN, "local task")),
        Some("todo".to_string())
    );
}

#[gpui::test]
fn body_edit_keeps_title_focus_across_refresh_and_dialog(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    app.enter_body_edit();

    app.desk.act(|w, window, cx| {
        let title = w.detail_editor().unwrap().title_input.clone();
        title.update(cx, |input, cx| input.focus(window, cx));
    });
    assert!(app.body_editing());
    assert!(app.title_focused());

    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    app.desk
        .wait("refresh to settle", |w| w.active_requests() == 0);
    assert!(app.title_focused(), "refresh must not steal title focus");
    app.type_text("!");
    assert_eq!(app.desk.typed_title(), "local task!");

    app.dispatch_cmd_k();
    app.desk.keys("escape");
    assert!(
        app.title_focused(),
        "palette Escape must return focus to title input"
    );
    app.type_text("?");
    assert_eq!(app.desk.typed_title(), "local task!?");
}

#[gpui::test]
fn create_more_keeps_text_typed_during_save_on_success(cx: &mut TestAppContext) {
    let mut app = App::with_remote_required_field(cx, true);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
        });
    });

    app.type_text("First task");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.body_textarea()
                .update(cx, |s, cx| s.set_value("first body", window, cx));
            f.due_input()
                .update(cx, |s, cx| s.set_value("2026-09-01", window, cx));
            f.tag_input()
                .update(cx, |s, cx| s.set_value("alpha", window, cx));
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("alice", window, cx));
        });
    });

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");

    assert_eq!(
        form.read_with(&app.desk.cx, |f, cx| f
            .title_input()
            .read(cx)
            .value()
            .to_string()),
        "",
        "Create more must empty title on submit"
    );

    app.type_text("Second task");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.body_textarea()
                .update(cx, |s, cx| s.set_value("second body", window, cx));
            f.due_input()
                .update(cx, |s, cx| s.set_value("2026-09-02", window, cx));
            f.tag_input()
                .update(cx, |s, cx| s.set_value("beta", window, cx));
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("bob", window, cx));
        });
    });

    app.machines.set_mode(Mode::Serve);
    app.desk.wait_task(WORK, "First task");
    app.desk
        .wait("create to settle", |w| w.active_requests() == 0);

    let (title, body, due, tag_input, owner) = form.read_with(&app.desk.cx, |f, cx| {
        (
            f.title_input().read(cx).value().to_string(),
            f.body_textarea().read(cx).value().to_string(),
            f.due_input().read(cx).value().to_string(),
            f.tag_input().read(cx).value().to_string(),
            f.required_field_input("owner")
                .unwrap()
                .read(cx)
                .value()
                .to_string(),
        )
    });
    assert_eq!(title, "Second task");
    assert_eq!(body, "second body");
    assert_eq!(due, "2026-09-02");
    assert_eq!(tag_input, "beta");
    assert_eq!(owner, "bob");
}

#[gpui::test]
fn create_more_restores_sent_text_when_save_fails_and_form_is_empty(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, false);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
        });
    });
    app.type_text("Will fail");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.body_textarea()
                .update(cx, |s, cx| s.set_value("fail body", window, cx));
            f.due_input()
                .update(cx, |s, cx| s.set_value("2026-09-05", window, cx));
        });
    });

    app.machines.set_mode(Mode::WorkBusy);
    app.desk.keys("cmd-enter");
    app.desk
        .wait("failing create to settle", |w| w.active_requests() == 0);

    let (title, body, due) = form.read_with(&app.desk.cx, |f, cx| {
        (
            f.title_input().read(cx).value().to_string(),
            f.body_textarea().read(cx).value().to_string(),
            f.due_input().read(cx).value().to_string(),
        )
    });
    assert_eq!(title, "Will fail");
    assert_eq!(body, "fail body");
    assert_eq!(due, "2026-09-05");
}

#[gpui::test]
fn create_more_failed_draft_swaps_and_survives_more_submits(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, true);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
            f.set_literal(true, cx);
        });
    });

    app.type_text("Task one");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.body_textarea()
                .update(cx, |s, cx| s.set_value("body one", window, cx));
            f.due_input()
                .update(cx, |s, cx| s.set_value("2026-09-10", window, cx));
            f.tag_input()
                .update(cx, |s, cx| s.set_value("urgent", window, cx));
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("alice", window, cx));
        });
    });

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");

    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(OWN, window, cx);
            f.set_literal(false, cx);
        });
    });
    app.type_text("Task two");

    app.machines.set_mode(Mode::WorkBusy);
    app.desk
        .wait("first failure to settle", |w| w.active_requests() == 0);
    assert_eq!(
        form.read_with(&app.desk.cx, |f, cx| f
            .title_input()
            .read(cx)
            .value()
            .to_string()),
        "Task two"
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Task one".to_string()]
    );

    app.desk.click("create-restore-draft-0");
    let (proj, title, body, due, literal, owner, tags, banner_titles) =
        form.read_with(&app.desk.cx, |f, cx| {
            (
                f.selected_project_id().to_string(),
                f.title_input().read(cx).value().to_string(),
                f.body_textarea().read(cx).value().to_string(),
                f.due_input().read(cx).value().to_string(),
                f.literal(),
                f.required_field_input("owner")
                    .unwrap()
                    .read(cx)
                    .value()
                    .to_string(),
                f.selected_tags().iter().cloned().collect::<Vec<_>>(),
                f.failed_draft_titles(),
            )
        });
    assert_eq!(proj, WORK);
    assert_eq!(title, "Task one");
    assert_eq!(body, "body one");
    assert_eq!(due, "2026-09-10");
    assert!(literal);
    assert_eq!(owner, "alice");
    assert_eq!(tags, vec!["urgent".to_string()]);
    assert_eq!(banner_titles, vec!["Task two".to_string()]);

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");
    app.type_text("Task three");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("carol", window, cx));
        });
    });
    app.machines.set_mode(Mode::WorkBusy);
    app.desk
        .wait("second failure to settle", |w| w.active_requests() == 0);
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Task two".to_string(), "Task one".to_string()]
    );

    app.machines.set_mode(Mode::Serve);
    app.desk.keys("cmd-enter");
    app.desk.wait_task(WORK, "Task three");
    app.desk
        .wait("third create to settle", |w| w.active_requests() == 0);
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Task two".to_string(), "Task one".to_string()]
    );
    assert!(
        form.read_with(&app.desk.cx, |f, cx| f.has_text(cx)),
        "failed drafts must count as unsent text"
    );

    app.desk.keys(CLOSE);
    app.desk.pass(Duration::from_millis(50));
    let step = app.desk.view.read_with(&app.desk.cx, |w, cx| {
        w.leave_dialog().map(|d| d.read(cx).step().clone())
    });
    assert_eq!(step, Some(LeaveStep::Unsaved));

    app.desk.click("leave-primary-btn");
    app.desk.pass(Duration::from_millis(50));
    let step = app.desk.view.read_with(&app.desk.cx, |w, cx| {
        w.leave_dialog().map(|d| d.read(cx).step().clone())
    });
    assert!(
        matches!(step, Some(LeaveStep::Failed { ref reason, .. }) if reason.contains("failed drafts")),
        "saving with only failed drafts must explain them, got {step:?}"
    );
    app.desk.keys("escape");

    app.desk.cx.update(|_, cx| {
        form.update(cx, |f, cx| f.set_create_more(false, cx));
    });
    app.type_text("Task four");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("dave", window, cx));
        });
    });
    app.desk.keys("cmd-enter");
    app.desk.wait_task(WORK, "Task four");
    app.desk
        .wait("fourth create to settle", |w| w.active_requests() == 0);
    assert!(
        app.desk.read(|w| w.quick_create_view().is_some()),
        "modal must stay open while failed drafts remain even when Create more is off"
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Task two".to_string(), "Task one".to_string()]
    );
}

#[gpui::test]
fn palette_focus_commands_keep_their_target_focus(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    assert!(!app.body_editing());

    app.dispatch_cmd_k();
    app.type_text("Edit / Preview Body");
    app.desk.keys("enter");
    app.desk.wait("body edit mode to open from palette", |w| {
        w.detail_editor().is_some_and(|e| e.body_editing())
    });
    assert!(app.body_focused());
    app.desk.keys("x");
    assert_eq!(app.body_value(), "xhello world");

    app.desk
        .act(|w, window, cx| w.discard_detail_body(window, cx));
    app.dispatch_cmd_k();
    app.type_text("Search Tasks");
    app.desk.keys("enter");
    app.desk
        .wait("return to task list", |w| w.model().route == Route::List);
    app.type_text("local");
    let query = app.desk.view.read_with(&app.desk.cx, |w, cx| {
        w.search_input().read(cx).value().to_string()
    });
    assert_eq!(query, "local");
}

#[gpui::test]
fn closing_during_create_more_save_asks_when_newer_text_would_be_lost(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, false);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
        });
    });
    app.type_text("In flight task");

    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");
    app.type_text("Unsent second task");

    app.desk.keys(CLOSE);
    app.desk.pass(Duration::from_millis(50));
    let step = app.desk.view.read_with(&app.desk.cx, |w, cx| {
        w.leave_dialog().map(|d| d.read(cx).step().clone())
    });
    assert_eq!(
        step,
        Some(LeaveStep::Unsaved),
        "closing with newer unsent text in Create more must ask before losing it"
    );

    app.desk.click("leave-primary-btn");
    app.desk.pass(Duration::from_millis(50));
    let step = app.desk.view.read_with(&app.desk.cx, |w, cx| {
        w.leave_dialog().map(|d| d.read(cx).step().clone())
    });
    assert!(
        matches!(step, Some(LeaveStep::Failed { ref reason, .. }) if reason.contains("still being created")),
        "saving while a Create more request is in flight must explain the wait, got {step:?}"
    );
    app.machines.set_mode(Mode::Serve);
}

#[gpui::test]
fn due_picker_arrows_override_prefilled_date_and_typing_resets(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    assert_eq!(app.due_of(OWN, "local task"), Some("2027-03-01".into()));

    app.desk.act(|w, window, cx| w.open_due_picker(window, cx));
    app.desk.keys("down");
    app.desk.keys("enter");
    app.desk.wait("due date to update to tomorrow", |w| {
        w.model()
            .project_snapshot(OWN)
            .and_then(|p| p.tasks.iter().find(|r| r.summary.title == "local task"))
            .and_then(|r| r.summary.due.as_deref())
            == Some("2026-08-11")
    });

    app.desk.act(|w, window, cx| w.open_due_picker(window, cx));
    app.desk.keys("down");
    app.desk.keys("cmd-a");
    app.type_text("2026-12-25");
    app.desk.keys("enter");
    app.desk
        .wait("due date to update to typed date after arrow", |w| {
            w.model()
                .project_snapshot(OWN)
                .and_then(|p| p.tasks.iter().find(|r| r.summary.title == "local task"))
                .and_then(|r| r.summary.due.as_deref())
                == Some("2026-12-25")
        });

    app.desk.act(|w, window, cx| w.open_due_picker(window, cx));
    app.desk.keys("cmd-a backspace");
    app.desk.keys("enter");
    app.desk.wait("empty field takes highlighted preset", |w| {
        w.model()
            .project_snapshot(OWN)
            .and_then(|p| p.tasks.iter().find(|r| r.summary.title == "local task"))
            .and_then(|r| r.summary.due.as_deref())
            == Some("2026-08-10")
    });

    app.desk.act(|w, window, cx| w.open_due_picker(window, cx));
    app.desk.keys("down down down enter");
    app.desk.wait("due date cleared via preset", |w| {
        w.model()
            .project_snapshot(OWN)
            .and_then(|p| p.tasks.iter().find(|r| r.summary.title == "local task"))
            .is_some_and(|r| r.summary.due.is_none())
    });
}

#[gpui::test]
fn due_picker_unreadable_date_stays_open_unless_arrow_pressed(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    app.open_task(OWN, "local task");
    assert_eq!(app.due_of(OWN, "local task"), Some("2027-03-01".into()));

    app.desk.act(|w, window, cx| w.open_due_picker(window, cx));
    app.desk.keys("cmd-a");
    app.type_text("not-a-date");
    app.desk.keys("enter");
    assert!(
        app.has_dialog(),
        "unreadable date must not be replaced by highlighted preset without arrow"
    );
    assert_eq!(app.due_of(OWN, "local task"), Some("2027-03-01".into()));

    app.desk.keys("down");
    app.desk.keys("enter");
    app.desk
        .wait("arrow after unreadable date selects preset", |w| {
            w.model()
                .project_snapshot(OWN)
                .and_then(|p| p.tasks.iter().find(|r| r.summary.title == "local task"))
                .and_then(|r| r.summary.due.as_deref())
                == Some("2026-08-11")
        });
}

#[gpui::test]
fn body_edit_cmd_enter_with_preferences_open_returns_focus_to_page(cx: &mut TestAppContext) {
    let mut app = App::open(cx);
    let _prefs = Preferences::open(&mut app.desk, cx, WindowCommand::AddSource);
    app.open_task(OWN, "local task");
    app.enter_body_edit();
    app.type_text("updated ");

    app.desk.keys("cmd-enter");
    app.desk.wait("save to succeed and exit edit mode", |w| {
        w.active_requests() == 0 && w.detail_editor().is_some_and(|e| !e.body_editing())
    });
    assert!(!app.body_focused());

    app.desk.keys("x");
    app.desk.wait("page shortcut marks task done", |w| {
        state_of(w, OWN, "local task") == Some("done".to_string())
    });
}

#[gpui::test]
fn create_more_refuses_restore_when_project_is_removed(cx: &mut TestAppContext) {
    let mut app = App::with_direct_remote(cx, true);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
        });
    });

    app.type_text("Orphan draft");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("alice", window, cx));
        });
    });
    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");

    app.type_text("Unsent work task");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("bob", window, cx));
        });
    });
    app.machines.set_mode(Mode::WorkBusy);
    app.desk
        .wait("failing create to settle", |w| w.active_requests() == 0);
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Orphan draft".to_string()]
    );

    let own_count_before = app
        .desk
        .read(|w| w.model().project_snapshot(OWN).unwrap().tasks.len());
    let service = CadetService::new(app.machines.mac());
    service.remove_source("studio").unwrap();
    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    app.desk.wait("source removal reflected in workspace", |w| {
        w.model().project_snapshot(WORK).is_none()
    });

    let (proj, title, owner) = form.read_with(&app.desk.cx, |f, cx| {
        (
            f.selected_project_id().to_string(),
            f.title_input().read(cx).value().to_string(),
            f.required_field_input("owner")
                .unwrap()
                .read(cx)
                .value()
                .to_string(),
        )
    });
    assert_eq!(proj, WORK, "open form must keep its selected project");
    assert_eq!(title, "Unsent work task");
    assert_eq!(owner, "bob");

    app.desk.keys("cmd-enter");
    assert_eq!(
        app.desk
            .read(|w| w.model().project_snapshot(OWN).unwrap().tasks.len()),
        own_count_before,
        "Cmd+Enter must not create a task in another project"
    );
    assert!(
        form.read_with(&app.desk.cx, |f, _| f.form_error().map(String::from))
            .is_some_and(|e| e.contains("no longer available"))
    );

    app.desk.click("create-restore-draft-0");
    assert_eq!(
        form.read_with(&app.desk.cx, |f, cx| f
            .title_input()
            .read(cx)
            .value()
            .to_string()),
        "Unsent work task",
        "manual Restore must refuse and keep newer text untouched when project is gone"
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Orphan draft".to_string()]
    );
    assert!(
        form.read_with(&app.desk.cx, |f, _| f.form_error().map(String::from))
            .is_some_and(|e| e.contains("no longer available"))
    );

    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| f.select_project_by_id(OWN, window, cx));
    });
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_project_id().to_string()),
        OWN
    );
}

#[gpui::test]
fn create_more_restores_other_project_draft_while_selected_project_is_removed(
    cx: &mut TestAppContext,
) {
    let mut app = App::with_direct_remote(cx, false);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
        });
    });

    app.type_text("Work draft");
    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");

    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| f.select_project_by_id(OWN, window, cx));
    });
    app.type_text("Own draft");
    app.machines.set_mode(Mode::WorkBusy);
    app.desk
        .wait("failing create to settle", |w| w.active_requests() == 0);

    app.desk.click("create-restore-draft-0");
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_project_id().to_string()),
        WORK
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Own draft".to_string()]
    );

    let service = CadetService::new(app.machines.mac());
    service.remove_source("studio").unwrap();
    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    app.desk.wait("source removal reflected in workspace", |w| {
        w.model().project_snapshot(WORK).is_none()
    });
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_project_id().to_string()),
        WORK
    );

    app.desk.click("create-restore-draft-0");
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_project_id().to_string()),
        OWN
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, cx| f
            .title_input()
            .read(cx)
            .value()
            .to_string()),
        "Own draft"
    );
}

#[gpui::test]
fn create_form_keeps_fields_and_state_across_workspace_refresh(cx: &mut TestAppContext) {
    let mut app = App::with_remote_required_field(cx, true);
    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_state("doing", cx);
        });
    });
    app.type_text("Keep me");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.required_field_input("owner")
                .unwrap()
                .update(cx, |s, cx| s.set_value("alice", window, cx));
        });
    });

    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    app.desk
        .wait("workspace refresh to settle", |w| w.active_requests() == 0);

    let (proj, title, state, owner) = form.read_with(&app.desk.cx, |f, cx| {
        (
            f.selected_project_id().to_string(),
            f.title_input().read(cx).value().to_string(),
            f.selected_state().to_string(),
            f.required_field_input("owner")
                .unwrap()
                .read(cx)
                .value()
                .to_string(),
        )
    });
    assert_eq!(proj, WORK);
    assert_eq!(title, "Keep me");
    assert_eq!(state, "doing");
    assert_eq!(owner, "alice");
}

#[gpui::test]
fn create_form_and_failed_draft_fall_back_to_default_priority_when_removed(
    cx: &mut TestAppContext,
) {
    let machines = Machines::legacy();
    let work_cfg = machines.root().join("work/project.toml");
    let base_cfg = std::fs::read_to_string(&work_cfg).unwrap();
    std::fs::write(
        &work_cfg,
        format!(
            "{base_cfg}\n[priorities]\nvalues = [\"urgent\", \"high\", \"normal\", \"low\"]\ndefault = \"normal\"\n"
        ),
    )
    .unwrap();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    service
        .create_task(
            WORK,
            CreateDraft {
                title: "remote task".into(),
                body: "initial body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let mut desk = Desk::open_app(&machines, cx);
    desk.wait_synced();
    let mut app = App { machines, desk };

    app.desk
        .act(|w, window, cx| w.open_quick_create(window, cx));
    let form = app
        .desk
        .read(|w| w.quick_create_view())
        .expect("quick create open");
    app.desk.cx.update(|window, cx| {
        form.update(cx, |f, cx| {
            f.select_project_by_id(WORK, window, cx);
            f.set_create_more(true, cx);
            f.set_priority(cadet_core::Priority::from("urgent"), cx);
        });
    });

    app.type_text("Draft with removed priority");
    app.machines.set_mode(Mode::Held);
    app.desk.keys("cmd-enter");

    app.type_text("Live form with removed priority");
    app.machines.set_mode(Mode::WorkBusy);
    app.desk
        .wait("failing create to settle", |w| w.active_requests() == 0);
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.failed_draft_titles()),
        vec!["Draft with removed priority".to_string()]
    );
    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_priority()),
        cadet_core::Priority::from("urgent")
    );

    std::fs::write(
        &work_cfg,
        format!(
            "{base_cfg}\n[priorities]\nvalues = [\"high\", \"normal\", \"low\"]\ndefault = \"high\"\n"
        ),
    )
    .unwrap();
    app.machines.set_mode(Mode::Serve);
    app.desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    app.desk
        .wait("updated priorities reflected in workspace", |w| {
            w.active_requests() == 0
                && w.model()
                    .project_snapshot(WORK)
                    .and_then(|p| p.config.as_ref())
                    .is_some_and(|c| c.priorities.default == "high")
        });

    assert_eq!(
        form.read_with(&app.desk.cx, |f, _| f.selected_priority()),
        cadet_core::Priority::from("high"),
        "sync_projects must fall back a removed priority to the project's default"
    );

    app.desk.cx.update(|_, cx| {
        form.update(cx, |f, cx| {
            f.set_priority(cadet_core::Priority::from("low"), cx);
        });
    });
    app.desk.click("create-restore-draft-0");
    let (title, priority) = form.read_with(&app.desk.cx, |f, cx| {
        (
            f.title_input().read(cx).value().to_string(),
            f.selected_priority(),
        )
    });
    assert_eq!(title, "Draft with removed priority");
    assert_eq!(
        priority,
        cadet_core::Priority::from("high"),
        "restoring a failed draft must fall back a removed priority to the project's default"
    );
}
