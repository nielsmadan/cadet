use crate::support::desk::{BASE, Desk, WORK, draft, find, form, state_of, today};
use crate::support::preferences::Preferences;
use crate::support::{self, Machines, Mode, TOKEN};
use cadet_app::{TaskChanges, outbox::Outbox};
use cadet_desktop::remote::ProblemKind;
use cadet_desktop::service::CadetService;
use cadet_desktop::shortcuts::WindowCommand;
use cadet_desktop::state::{NavTarget, Route, SmartView};
use cadet_registry::{ProjectRename, Registry};
use gpui::TestAppContext;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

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
            .endpoint(),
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
fn a_source_cancelled_while_connecting_is_not_kept(cx: &mut TestAppContext) {
    is_not_kept_after(cx, |mut prefs| prefs.keys("escape"));
}

#[gpui::test]
fn a_source_is_not_kept_when_preferences_close_while_connecting(cx: &mut TestAppContext) {
    is_not_kept_after(cx, |Preferences { view, mut cx }| {
        drop(view);
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
    });
}

fn is_not_kept_after(cx: &mut TestAppContext, leave: impl FnOnce(Preferences)) {
    let machines = Machines::new();
    let mut desk = Desk::open(&machines, cx);
    let mut prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);
    prefs.type_text("studio");
    prefs.keys("tab");
    prefs.type_text(&machines.url());
    prefs.keys("tab tab");
    prefs.type_text(TOKEN);
    machines.set_mode(Mode::Held);
    prefs.keys("enter");
    assert_eq!(prefs.form_error(), None);
    assert!(desk.read(|w| w.active_requests() > 0));

    leave(prefs);
    machines.set_mode(Mode::Serve);
    desk.wait("the answer", |w| w.active_requests() == 0);

    let config = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    assert!(!config.contains("studio"), "{config}");
    let credentials = std::fs::read_to_string(machines.mac().join("credentials.toml"));
    assert!(!credentials.unwrap_or_default().contains(TOKEN));
    assert!(desk.read(|w| w.model().sources.is_empty()));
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

    prefs.keys("tab tab tab tab");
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
fn an_older_source_cannot_save_while_it_is_gone(cx: &mut TestAppContext) {
    let mut machines = Machines::legacy();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the stop", |w| w.model().remote_problem(WORK).is_some());

    desk.type_title("typed while it is gone");
    assert_eq!(desk.typed_title(), "first of work");
    desk.wait("the answers", |w| w.active_requests() == 0);
    desk.act(|w, window, cx| w.open_state_picker(window, cx));
    desk.act(|w, window, cx| w.open_delete_confirm(None, window, cx));
    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.act(|w, _, cx| w.request_complete_task(task.clone(), cx));
    assert!(!desk.cx.update(gpui_component::WindowExt::has_active_dialog));
    assert_eq!(desk.read(|w| w.active_requests()), 0);
}

#[gpui::test]
fn an_older_sources_controls_wait_for_its_return(cx: &mut TestAppContext) {
    let mut machines = Machines::legacy();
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
    desk.wait("both projects to support background saving", |w| {
        [WORK, BASE].into_iter().all(|project| {
            w.model()
                .project_snapshot(project)
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|remote| remote.queue.enabled())
        })
    });
    let order: Vec<String> = desk.read(|w| {
        let projects = &w.model().snapshot.projects;
        projects.iter().map(|p| p.project.id.clone()).collect()
    });
    assert_eq!(order, ["own", BASE, WORK]);

    let queue = Outbox::open(&machines.mac()).unwrap();
    let wait_for_delivery = |desk: &mut Desk| {
        desk.wait("the queued changes to reach the server", |w| {
            w.active_requests() == 0 && queue.waiting_changes().unwrap().is_empty()
        });
        assert!(queue.problems().unwrap().is_empty());
    };

    for project in [WORK, BASE] {
        desk.act(|w, _, cx| {
            w.request_create_task(project.into(), draft("made on the mac"), cx);
        });
        let task = desk.wait_task(project, "made on the mac");
        let edited = TaskChanges {
            title: Some("edited on the mac".into()),
            ..Default::default()
        };
        desk.act(|w, _, cx| w.request_triage_update(task.clone(), edited, cx));
        desk.wait_task(project, "edited on the mac");
        desk.act(|w, _, cx| w.request_move_task(task.clone(), "doing".into(), cx));
        desk.wait("the move", |w| {
            state_of(w, project, "edited on the mac").as_deref() == Some("doing")
        });
        if project == WORK {
            wait_for_delivery(&mut desk);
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
    wait_for_delivery(&mut desk);
    let files = machines.work_files();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        desk.read(|w| w.model().smart_view_count(SmartView::Active)),
        1
    );

    desk.act(|w, _, cx| w.request_undo_project(WORK.into(), cx));
    assert_eq!(
        desk.toast(),
        "Undo is unavailable for server projects. Use Take back in Task sync for changes waiting to be sent."
    );
}

#[gpui::test]
fn a_source_rename_updates_an_open_page_and_the_prerequisite_picker(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let service = CadetService::new(machines.mac());
    let first = desk.task(WORK, "first of work");
    let alternative = service
        .create_task(WORK, draft("another task"), today())
        .unwrap();
    let second = service
        .create_task(WORK, draft("second of work"), today())
        .unwrap();
    desk.act(|w, _, cx| w.request_refresh_project(WORK, cx));
    desk.wait_task(WORK, "second of work");
    desk.open_task(&first);
    let revision = desk.read(|w| w.detail_editor().unwrap().detail.revision.clone());
    let mut reg = Registry::load_from(machines.mac()).unwrap();
    reg.update(|reg| {
        reg.put_rename(
            WORK,
            &ProjectRename {
                prefix: Some("DESK".into()),
                name: Some("Day work".into()),
            },
        )
    })
    .unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the changed settings", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.task.key.to_string() == "DESK-1")
            && w.model()
                .project_snapshot(WORK)
                .is_some_and(|p| p.short_name() == "Day work")
    });
    assert_eq!(
        desk.read(|w| w.detail_editor().unwrap().detail.revision.clone()),
        revision
    );
    assert_eq!(desk.task(WORK, "second of work").key.to_string(), "DESK-3");
    let matches = desk
        .read(|w| cadet_desktop::shortcuts::CommandContext::from_model(w.model(), "DESK-3").tasks);
    assert_eq!(matches[0].task_ref.uid, second.created.uid);
    assert_eq!(matches[0].project_name, "Day work · studio");
    desk.click("detail-copy-key-btn");
    assert_eq!(
        desk.cx
            .update(|_, cx| cx.read_from_clipboard().unwrap().text()),
        Some("DESK-1".into())
    );
    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.cx.simulate_input("DESK-3");
    desk.keys("enter");
    desk.wait("the prerequisite", |w| {
        w.detail_editor().is_some_and(|e| {
            e.detail
                .dependencies
                .iter()
                .any(|dep| dep.uid == second.created.uid && dep.key.as_deref() == Some("DESK-3"))
        })
    });
    desk.wait("the prerequisite in the server cache", |_| {
        service.load_cached_eligibility(WORK).unwrap()[&first.uid]
            .eligibility
            .waits
            .iter()
            .any(|dep| dep.key.as_deref() == Some("DESK-3"))
    });
    let server = CadetService::new(machines.studio())
        .load_task_detail("work", &first.uid)
        .unwrap();
    assert_eq!(server.task.key.to_string(), "WRK-1");
    assert_eq!(server.dependencies[0].key.as_deref(), Some("WRK-3"));
    for key in ["DESK-2", "studio/work/WRK-2"] {
        let changed = service
            .add_dependency(WORK, &second.created.uid, key, today())
            .unwrap();
        assert_eq!(
            changed.written.depends_on.as_slice(),
            std::slice::from_ref(&alternative.created.uid)
        );
        service
            .remove_dependency(WORK, &second.created.uid, key, today())
            .unwrap();
    }
    reg.update(|reg| reg.put_rename(WORK, &ProjectRename::default()))
        .unwrap();
    desk.pass(Duration::from_secs(3));
    desk.wait("the original keys", |w| {
        w.detail_editor().is_some_and(|e| {
            e.detail.task.key.to_string() == "WRK-1"
                && e.detail.dependencies[0].key.as_deref() == Some("WRK-3")
        }) && find(w, WORK, "second of work").is_some_and(|task| task.key.to_string() == "WRK-3")
    });
}

#[gpui::test]
fn saving_a_source_in_preferences_preserves_its_project_rename(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    let mut reg = Registry::load_from(machines.mac()).unwrap();
    let renamed = ProjectRename {
        prefix: Some("DAY".into()),
        name: Some("Day work".into()),
    };
    reg.update(|reg| reg.put_rename(WORK, &renamed)).unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    let mut prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);
    prefs.cx.update(|window, cx| {
        prefs
            .view
            .update(cx, |s, cx| s.open_source("studio", window, cx))
    });
    prefs.cx.update(|window, cx| {
        let exclude = prefs.view.read(cx).editor().unwrap().exclude.clone();
        exclude.update(cx, |input, cx| input.focus(window, cx));
    });
    prefs.type_text("private-*");
    prefs.keys("enter");
    prefs.wait("the source to be saved", |p| !p.is_editing());
    desk.wait_synced();
    let saved = Registry::load_from(machines.mac()).unwrap();
    assert_eq!(saved.source("studio").unwrap().exclude, ["private-*"]);
    assert_eq!(saved.project_rename(WORK), Some(&renamed));
    assert_eq!(
        desk.read(|w| w
            .model()
            .project_snapshot(WORK)
            .unwrap()
            .prefix()
            .unwrap()
            .to_string()),
        "DAY"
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
    let machines = Machines::legacy();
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
    desk.act(|w, _, cx| {
        w.request_create_task("own".into(), draft("local"), cx);
    });
    desk.wait_task("own", "local");
    assert!(desk.read(|w| w.model().sources[0].asking));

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
    desk.wait_task(WORK, "typed while it was up");
    assert_eq!(desk.typed_title(), "typed while it was up");

    machines.set_mode(Mode::Serve);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the source to answer again", |w| {
        w.model().remote_problem(WORK).is_none()
    });
    desk.wait("the queued title to reach the server", |_| {
        machines.work_files()[0].contains("typed while it was up")
    });
}

#[gpui::test]
fn a_stopped_source_and_a_rejected_token_are_told_apart(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    desk.wait("background saving support", |w| {
        w.model()
            .project_snapshot(WORK)
            .unwrap()
            .remote
            .as_ref()
            .unwrap()
            .queue
            .enabled()
    });

    machines.set_mode(Mode::Reject);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the rejection", |w| {
        w.model().remote_problem(WORK).is_some()
    });
    assert_eq!(desk.problem(WORK), Some(ProblemKind::TokenRejected));
    assert_eq!(desk.read(|w| w.model().edit_block(WORK)), None);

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
    let mut machines = Machines::legacy();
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
fn a_save_answered_with_cadet_503_says_not_saved(cx: &mut TestAppContext) {
    let machines = Machines::legacy();
    let mut desk = Desk::with_source(&machines, cx);
    let task = desk.task(WORK, "first of work");
    desk.open_task(&task);
    desk.type_title("typed while refused");
    machines.set_mode(Mode::WorkBusy);
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait_for("the save refusal toast", Duration::from_secs(10), |w| {
        w.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("Not saved"))
    });
    assert_eq!(desk.toast(), "Not saved, not available: project is busy");
    assert_eq!(desk.typed_title(), "typed while refused");
    assert!(desk.read(|w| w.detail_editor().unwrap().title_dirty));
}

#[gpui::test]
fn a_create_without_an_answer_is_sent_once(cx: &mut TestAppContext) {
    let machines = Machines::legacy();
    let mut desk = Desk::with_source(&machines, cx);
    let before = machines.creates.load(Ordering::SeqCst);
    machines.set_mode(Mode::CreateUnanswered);
    desk.act(|w, _, cx| {
        w.request_create_task(WORK.into(), draft("answer lost"), cx);
    });
    desk.wait_for("confirmation via read-back", Duration::from_secs(45), |w| {
        w.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("Created "))
    });
    assert!(desk.toast().contains("Created "), "{}", desk.toast());
    assert_eq!(machines.creates.load(Ordering::SeqCst), before + 1);
    let landed = machines.work_files();
    assert_eq!(
        landed.iter().filter(|f| f.contains("answer lost")).count(),
        1
    );

    machines.set_mode(Mode::CreateAndReadbackUnanswered);
    desk.act(|w, _, cx| {
        w.request_create_task(WORK.into(), draft("readback lost"), cx);
    });
    desk.wait_for("the unconfirmed failure", Duration::from_secs(20), |w| {
        w.model()
            .transient_toast
            .as_ref()
            .is_some_and(|toast| toast.contains("may or may not have been saved"))
    });
    assert!(
        desk.toast().contains("may or may not have been saved"),
        "{}",
        desk.toast()
    );

    machines.set_mode(Mode::Serve);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait_task(WORK, "readback lost");
    assert_eq!(machines.creates.load(Ordering::SeqCst), before + 2);
    let landed = machines.work_files();
    assert_eq!(
        landed
            .iter()
            .filter(|f| f.contains("readback lost"))
            .count(),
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
    desk.wait("the new task to arrive", |_| {
        machines
            .work_files()
            .iter()
            .any(|text| text.contains("through the old entry"))
    });

    machines.set_mode(Mode::Reject);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the rejection", |w| {
        w.model()
            .remote_problem("legacy")
            .is_some_and(|p| p.kind == ProblemKind::TokenRejected)
    });
    assert!(desk.read(|w| find(w, "legacy", "through the old entry").is_some()));
}

#[gpui::test]
fn source_form_filters_with_wildcards_and_exclusions_and_discovers_new_server_projects(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let mut desk = Desk::open(&machines, cx);
    let mut prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);

    prefs.type_text("studio");
    prefs.keys("tab");
    prefs.type_text(&machines.url());
    prefs.keys("tab tab");
    prefs.type_text(TOKEN);
    prefs.keys("tab");
    prefs.type_text("*");
    prefs.keys("tab");
    prefs.type_text("base, private-*");
    prefs.keys("enter");
    prefs.wait("the source to be saved", |p| !p.is_editing());

    desk.wait("studio/work to sync", |w| {
        w.model()
            .project_snapshot(WORK)
            .is_some_and(|p| p.remote.as_ref().unwrap().synced_ms.is_some())
            && w.model().sources.iter().all(|s| !s.asking)
    });
    assert!(desk.read(|w| w.model().project_snapshot(BASE).is_none()));

    let cfg = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    assert!(cfg.contains("projects = [\"*\"]"), "{cfg}");
    assert!(cfg.contains("exclude = [\"base\", \"private-*\"]"), "{cfg}");

    let extra_dir = machines.studio().join("../extra");
    let priv_dir = machines.studio().join("../private-secret");
    support::write_project(
        &machines.studio(),
        "extra",
        "EXT",
        cadet_registry::BackendKind::Markdown,
        &extra_dir,
    );
    support::write_project(
        &machines.studio(),
        "private-secret",
        "PRV",
        cadet_registry::BackendKind::Markdown,
        &priv_dir,
    );

    desk.act(|w, _, cx| w.request_refresh_source("studio", cx));
    desk.wait("studio/extra to appear after refresh", |w| {
        w.model()
            .project_snapshot("studio/extra")
            .is_some_and(|p| p.remote.as_ref().unwrap().synced_ms.is_some())
            && w.model().sources.iter().all(|s| !s.asking)
    });
    assert!(desk.read(|w| {
        w.model()
            .project_snapshot("studio/private-secret")
            .is_none()
    }));
    assert!(desk.read(|w| w.model().project_snapshot(BASE).is_none()));

    let (projects_val, exclude_val) = prefs.cx.update(|window, cx| {
        prefs.view.update(cx, |s, cx| {
            s.open_source("studio", window, cx);
            let ed = s.editor().unwrap();
            (
                ed.projects.read(cx).value().to_string(),
                ed.exclude.read(cx).value().to_string(),
            )
        })
    });
    assert_eq!(projects_val, "*");
    assert_eq!(exclude_val, "base, private-*");
}

#[gpui::test]
fn local_task_depends_on_server_task_with_aliases_offline_blocking_move_and_uid_removal(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let service = CadetService::new(machines.mac());
    let server_service = CadetService::new(machines.studio());

    let mut reg = Registry::load_from(machines.mac()).unwrap();
    reg.update(|reg| {
        reg.put_rename(
            WORK,
            &ProjectRename {
                prefix: Some("SWORK".into()),
                name: Some("Studio work".into()),
            },
        )
    })
    .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("renamed source prefix", |w| {
        w.model().project_snapshot(WORK).is_some_and(|p| {
            p.tasks
                .iter()
                .any(|r| r.summary.key.to_string() == "SWORK-1")
        })
    });

    let local_task = service
        .create_task("own", draft("Local dependent"), today())
        .unwrap()
        .created;
    let server_task = desk.task(WORK, "first of work");
    desk.act(|w, _, cx| w.request_refresh_project("own", cx));
    desk.wait_task("own", "Local dependent");

    assert!(
        service
            .add_dependency(WORK, &server_task.uid, "own/OWN-1", today())
            .is_err()
    );

    desk.open_task(&local_task);
    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.cx.simulate_input("SWORK-1");
    desk.keys("enter");
    desk.wait("server prerequisite linked", |w| {
        w.detail_editor().is_some_and(|e| {
            e.detail.dependencies.iter().any(|dep| {
                dep.uid == server_task.uid
                    && dep.project.as_deref() == Some(WORK)
                    && dep.key.as_deref() == Some("SWORK-1")
                    && dep.reason == Some("unfinished")
            })
        })
    });
    assert!(desk.read(|w| {
        let row = w
            .model()
            .project_snapshot("own")
            .unwrap()
            .tasks
            .iter()
            .find(|r| r.summary.uid == local_task.uid)
            .unwrap();
        !row.is_eligible && row.waits[0].key.as_deref() == Some("SWORK-1")
    }));

    let cached = service.load_cached_eligibility("own").unwrap();
    assert!(!cached[&local_task.uid].eligibility.is_eligible);
    assert_eq!(
        cached[&local_task.uid].eligibility.waits[0].reason,
        Some("not_loaded_yet")
    );

    desk.act(|w, _, cx| w.request_complete_task(server_task.clone(), cx));
    desk.wait("local task becomes eligible", |w| {
        w.model()
            .project_snapshot("own")
            .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
            .is_some_and(|r| r.is_eligible && r.waits.is_empty())
            && w.detail_editor().is_some_and(|e| {
                e.detail.dependencies.first().is_some_and(|dep| {
                    dep.reason.is_none() && dep.key.as_deref() == Some("SWORK-1")
                })
            })
    });

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("local task blocks while server unreachable", |w| {
        w.model().remote_problem(WORK).is_some()
            && w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| {
                    !r.is_eligible
                        && r.waits
                            .first()
                            .is_some_and(|dep| dep.reason == Some("unreadable_project"))
                })
            && w.detail_editor().is_some_and(|e| {
                e.detail
                    .dependencies
                    .first()
                    .is_some_and(|dep| dep.reason == Some("unreadable_project"))
            })
    });

    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("local task recovers eligibility", |w| {
        w.model().remote_problem(WORK).is_none()
            && w.model().sources.iter().all(|s| !s.asking)
            && w.active_requests() == 0
            && w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| r.is_eligible && r.waits.is_empty())
    });

    let moved_dir = machines.root().join("moved");
    support::write_project(
        &machines.studio(),
        "moved",
        "MOV",
        cadet_registry::BackendKind::Markdown,
        &moved_dir,
    );
    let moved_file = std::fs::read_dir(machines.root().join("work"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .unwrap();
    let moved_body = std::fs::read_to_string(&moved_file)
        .unwrap()
        .replace("key: WRK-1", "key: MOV-1");
    server_service
        .delete_task("work", &server_task.uid, today())
        .unwrap();
    std::fs::write(moved_dir.join("moved-task.md"), moved_body).unwrap();
    server_service.load_project("work", today()).unwrap();
    server_service.load_project("moved", today()).unwrap();
    machines.stop();
    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("local task follows server move by stable uid", |w| {
        w.model().sources.iter().all(|s| !s.asking)
            && w.active_requests() == 0
            && w.detail_editor().is_some_and(|e| {
                e.detail.dependencies.first().is_some_and(|dep| {
                    dep.uid == server_task.uid
                        && dep.project.as_deref() == Some("studio/moved")
                        && dep.key.as_deref() == Some("MOV-1")
                        && dep.reason.is_none()
                })
            })
    });

    let requests_before_delete = machines.requests.load(Ordering::SeqCst);
    server_service
        .delete_task("moved", &server_task.uid, today())
        .unwrap();
    assert_eq!(
        machines.requests.load(Ordering::SeqCst),
        requests_before_delete
    );
    desk.act(|w, _, cx| w.request_refresh_project("studio/moved", cx));
    desk.wait("deleted prerequisite shows broken", |w| {
        w.model().sources.iter().all(|s| !s.asking)
            && w.active_requests() == 0
            && w.detail_editor().is_some_and(|e| {
                e.detail
                    .dependencies
                    .first()
                    .is_some_and(|dep| dep.reason == Some("not_found_in_source"))
            })
    });

    machines.stop();
    let rm_id = format!("detail-remove-prereq-0-{}", server_task.uid);
    desk.click(&rm_id);
    desk.wait("broken prerequisite removed offline", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.dependencies.is_empty())
            && w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| r.is_eligible && r.waits.is_empty())
    });
}

#[gpui::test]
fn local_and_remote_same_uid_isolation_window_edit_add_remove_and_server_loss(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    let service = CadetService::new(machines.mac());

    let mut reg = Registry::load_from(machines.mac()).unwrap();
    reg.update(|reg| {
        reg.put_rename(
            WORK,
            &ProjectRename {
                prefix: Some("SWORK".into()),
                name: Some("Studio work".into()),
            },
        )
    })
    .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("renamed source prefix", |w| {
        w.model().project_snapshot(WORK).is_some_and(|p| {
            p.tasks
                .iter()
                .any(|r| r.summary.key.to_string() == "SWORK-1")
        })
    });

    let server_task = desk.task(WORK, "first of work");
    let shared_uid = server_task.uid.clone();

    let mirror_dir = machines.root().join("mirror");
    support::write_project(
        &machines.mac(),
        "mirror",
        "MIR",
        cadet_registry::BackendKind::Markdown,
        &mirror_dir,
    );
    std::fs::write(
        mirror_dir.join("cloned.md"),
        format!(
            "---\nuid: {shared_uid}\nkey: MIR-1\ntitle: \"Done locally\"\nstate: done\ncreated: 2026-08-10T00:00:00Z\nupdated: 2026-08-10T00:00:00Z\n---\n"
        ),
    )
    .unwrap();
    service
        .create_task("mirror", draft("Keeper in mirror"), today())
        .unwrap();
    let local_task = service
        .create_task("own", draft("Local isolated task"), today())
        .unwrap()
        .created;
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("mirror and own loaded", |w| {
        w.model()
            .project_snapshot("mirror")
            .is_some_and(|p| p.tasks.len() == 2)
            && w.model()
                .project_snapshot("own")
                .is_some_and(|p| p.tasks.iter().any(|r| r.summary.uid == local_task.uid))
            && w.active_requests() == 0
    });

    desk.open_task(&local_task);
    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.cx.simulate_input("SWORK-1");
    desk.keys("enter");
    desk.wait(
        "server prerequisite blocks despite done local copy of same uid",
        |w| {
            w.detail_editor().is_some_and(|e| {
                e.detail.dependencies.len() == 1
                    && e.detail.dependencies[0].project.as_deref() == Some(WORK)
                    && e.detail.dependencies[0].key.as_deref() == Some("SWORK-1")
                    && e.detail.dependencies[0].reason == Some("unfinished")
            }) && w
                .model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| !r.is_eligible && r.waits.len() == 1)
                && w.active_requests() == 0
        },
    );

    desk.type_title("Local isolated edited");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait(
        "edited local task remains blocked on server prerequisite",
        |w| {
            w.detail_editor().is_some_and(|e| {
                e.detail.task.title == "Local isolated edited"
                    && e.detail.dependencies.len() == 1
                    && e.detail.dependencies[0].project.as_deref() == Some(WORK)
                    && e.detail.dependencies[0].reason == Some("unfinished")
            }) && w
                .model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| !r.is_eligible)
                && w.active_requests() == 0
        },
    );

    desk.act(|w, window, cx| w.open_add_prerequisite_picker(window, cx));
    desk.cx.simulate_input("mirror/MIR-1");
    desk.keys("enter");
    desk.wait("both authorities coexist with same uid", |w| {
        w.detail_editor().is_some_and(|e| {
            e.detail.dependencies.len() == 2
                && e.detail.dependencies[0].project.as_deref() == Some(WORK)
                && e.detail.dependencies[0].reason == Some("unfinished")
                && e.detail.dependencies[1].project.as_deref() == Some("mirror")
                && e.detail.dependencies[1].reason.is_none()
        }) && w.active_requests() == 0
    });

    let err = service
        .remove_dependency("own", &local_task.uid, &shared_uid, today())
        .unwrap_err()
        .to_string();
    assert!(err.contains("matches multiple prerequisites"), "{err}");

    let delete_err = service
        .delete_task("mirror", &shared_uid, today())
        .unwrap_err()
        .to_string();
    assert!(delete_err.contains("depends on it"), "{delete_err}");

    std::fs::remove_file(mirror_dir.join("cloned.md")).unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.open_task(&local_task);
    desk.wait(
        "missing local copy shows broken alongside remote copy",
        |w| {
            w.detail_editor().is_some_and(|e| {
                e.detail.dependencies.len() == 2
                    && e.detail.dependencies[0].project.as_deref() == Some(WORK)
                    && e.detail.dependencies[0].reason == Some("unfinished")
                    && e.detail.dependencies[1].key.is_none()
                    && e.detail.dependencies[1].reason == Some("missing")
            }) && w.active_requests() == 0
        },
    );

    let rm_local = format!("detail-remove-prereq-1-{shared_uid}");
    desk.click(&rm_local);
    desk.wait("only broken local copy removed from window", |w| {
        w.detail_editor().is_some_and(|e| {
            e.detail.dependencies.len() == 1
                && e.detail.dependencies[0].project.as_deref() == Some(WORK)
                && e.detail.dependencies[0].reason == Some("unfinished")
        }) && w.active_requests() == 0
    });

    desk.act(|w, _, cx| w.request_complete_task(server_task.clone(), cx));
    desk.wait(
        "local task becomes eligible once queued server completion verifies",
        |w| {
            w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| r.is_eligible && r.waits.is_empty())
                && w.detail_editor().is_some_and(|e| {
                    e.detail
                        .dependencies
                        .first()
                        .is_some_and(|dep| dep.reason.is_none())
                })
                && w.active_requests() == 0
        },
    );

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_project("own", cx));
    desk.wait(
        "local refresh detects server loss before source poll",
        |w| {
            w.model().remote_problem(WORK).is_none()
                && w.model()
                    .project_snapshot("own")
                    .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                    .is_some_and(|r| {
                        !r.is_eligible
                            && r.waits
                                .first()
                                .is_some_and(|dep| dep.reason == Some("unreadable_project"))
                    })
                && w.active_requests() == 0
        },
    );

    desk.type_title("Local edited before source poll");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    assert!(desk.read(|w| {
        w.model()
            .project_snapshot("own")
            .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
            .is_some_and(|r| {
                !r.is_eligible
                    && r.waits
                        .first()
                        .is_some_and(|dep| dep.reason == Some("unreadable_project"))
            })
    }));
    desk.wait(
        "window edit before source poll never marks task eligible from stale cache",
        |w| {
            w.detail_editor().is_some_and(|e| {
                e.detail.task.title == "Local edited before source poll"
                    && e.detail
                        .dependencies
                        .first()
                        .is_some_and(|dep| dep.reason == Some("unreadable_project"))
            }) && w
                .model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| {
                    !r.is_eligible
                        && r.waits
                            .first()
                            .is_some_and(|dep| dep.reason == Some("unreadable_project"))
                })
                && w.active_requests() == 0
        },
    );

    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("server loss blocks eligibility after cached success", |w| {
        w.model().remote_problem(WORK).is_some()
            && w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| {
                    !r.is_eligible
                        && r.waits
                            .first()
                            .is_some_and(|dep| dep.reason == Some("unreadable_project"))
                })
            && w.active_requests() == 0
    });

    desk.type_title("Local edited while server down");
    desk.act(|w, window, cx| w.commit_detail_title(window, cx));
    desk.wait(
        "window edit during server loss never marks task eligible from stale cache",
        |w| {
            w.detail_editor().is_some_and(|e| {
                e.detail.task.title == "Local edited while server down"
                    && e.detail
                        .dependencies
                        .first()
                        .is_some_and(|dep| dep.reason == Some("unreadable_project"))
            }) && w
                .model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| {
                    !r.is_eligible
                        && r.waits
                            .first()
                            .is_some_and(|dep| dep.reason == Some("unreadable_project"))
                })
                && w.active_requests() == 0
        },
    );

    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("eligibility recovers after server returns", |w| {
        w.model().remote_problem(WORK).is_none()
            && w.model()
                .project_snapshot("own")
                .and_then(|p| p.tasks.iter().find(|r| r.summary.uid == local_task.uid))
                .is_some_and(|r| r.is_eligible && r.waits.is_empty())
            && w.active_requests() == 0
    });
}

#[gpui::test]
fn sources_show_storage_type_and_server_version_including_offline_and_unknown(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);

    let version = desk
        .read(|w| w.model().sources[0].source.server_version.clone())
        .expect("server version should be captured from source");
    assert!(!version.is_empty());
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot(WORK)
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.storage)
        }),
        Some(cadet_sources::StorageKind::Markdown)
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot(BASE)
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.storage)
        }),
        Some(cadet_sources::StorageKind::Sqlite)
    );

    let _prefs = Preferences::open(&mut desk, cx, WindowCommand::AddSource);
    let settings = desk.read(|w| w.settings_view()).unwrap();
    let read_sources = |desk: &mut Desk| {
        desk.cx.read(|cx| {
            let data = settings.read(cx).sources_view().read(cx).data().read(cx);
            let list = data.sources.as_ref().expect("settings sources list");
            let versions: Vec<(String, Option<String>)> = list
                .states
                .iter()
                .map(|s| (s.source.name.clone(), s.source.server_version.clone()))
                .collect();
            (versions, list.source_projects.clone())
        })
    };

    let (versions, source_projects) = read_sources(&mut desk);
    assert_eq!(versions, vec![("studio".into(), Some(version.clone()))]);
    assert_eq!(
        source_projects.get("studio").cloned().unwrap(),
        vec![
            cadet_desktop::views::sources::SourceProjectInfo {
                name: "base".into(),
                storage: Some(cadet_sources::StorageKind::Sqlite),
                access: cadet_sources::ProjectAccess::Listed,
            },
            cadet_desktop::views::sources::SourceProjectInfo {
                name: "work".into(),
                storage: Some(cadet_sources::StorageKind::Markdown),
                access: cadet_sources::ProjectAccess::Listed,
            },
        ]
    );

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_source("studio", cx));
    desk.wait("offline problem", |w| {
        w.model().sources[0]
            .problem
            .as_ref()
            .is_some_and(|p| p.kind == ProblemKind::Unreachable)
    });
    assert_eq!(
        desk.read(|w| w.model().sources[0].source.server_version.clone()),
        Some(version.clone())
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot(WORK)
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.storage)
        }),
        Some(cadet_sources::StorageKind::Markdown)
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot(BASE)
                .and_then(|p| p.remote.as_ref())
                .and_then(|r| r.storage)
        }),
        Some(cadet_sources::StorageKind::Sqlite)
    );
    let (offline_versions, offline_projects) = read_sources(&mut desk);
    assert_eq!(
        offline_versions,
        vec![("studio".into(), Some(version.clone()))]
    );
    assert_eq!(offline_projects, source_projects);

    assert_eq!(
        cadet_desktop::views::glyphs::remote_storage_label(Some(
            cadet_sources::StorageKind::Markdown
        )),
        "Markdown"
    );
    assert_eq!(
        cadet_desktop::views::glyphs::remote_storage_label(Some(
            cadet_sources::StorageKind::Sqlite
        )),
        "SQLite"
    );
    assert_eq!(
        cadet_desktop::views::glyphs::remote_storage_label(Some(
            cadet_sources::StorageKind::Unknown
        )),
        "unknown"
    );
    assert_eq!(
        cadet_desktop::views::glyphs::remote_storage_label(None),
        "unknown"
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mock_url = format!("http://{}", listener.local_addr().unwrap());
    let stop_mock = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = std::sync::Arc::clone(&stop_mock);
    listener.set_nonblocking(true).unwrap();
    let mock_thread = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let list_body = r#"[{"id":"old","config_toml":"","config_version":1,"change_seq":0},{"id":"pg","config_toml":"","config_version":1,"change_seq":0,"storage":"postgres"}]"#;
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let (status, body) = if req.starts_with("GET /v1/projects ") {
                        ("200 OK", list_body)
                    } else {
                        ("404 Not Found", r#"{"code":"not_found","message":"nope"}"#)
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let service = CadetService::new(machines.mac());
    service
        .save_source(
            cadet_desktop::remote::SourceForm {
                name: "legacy".into(),
                kind: cadet_registry::CADET_SOURCE.into(),
                url: mock_url,
                account: None,
                token: Some(cadet_desktop::remote::Secret::new(TOKEN)),
                token_env: None,
                projects: None,
                exclude: Vec::new(),
                replace: false,
            },
            &|_| {},
        )
        .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("legacy source loaded", |w| {
        w.model()
            .source_state("legacy")
            .is_some_and(|s| s.source.synced_ms.is_some())
            && w.model().project_snapshot("legacy/old").is_some()
            && w.model().project_snapshot("legacy/pg").is_some()
    });
    assert_eq!(
        desk.read(|w| {
            w.model()
                .source_state("legacy")
                .unwrap()
                .source
                .server_version
                .clone()
        }),
        None
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("legacy/old")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage
        }),
        None
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("legacy/pg")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage
        }),
        Some(cadet_sources::StorageKind::Unknown)
    );
    let (all_versions, all_projects) = read_sources(&mut desk);
    assert_eq!(
        all_versions,
        vec![("studio".into(), Some(version)), ("legacy".into(), None),]
    );
    assert_eq!(
        all_projects.get("legacy").cloned().unwrap(),
        vec![
            cadet_desktop::views::sources::SourceProjectInfo {
                name: "old".into(),
                storage: None,
                access: cadet_sources::ProjectAccess::Listed,
            },
            cadet_desktop::views::sources::SourceProjectInfo {
                name: "pg".into(),
                storage: Some(cadet_sources::StorageKind::Unknown),
                access: cadet_sources::ProjectAccess::Listed,
            },
        ]
    );
    stop_mock.store(true, std::sync::atomic::Ordering::Relaxed);
    mock_thread.join().unwrap();
}

#[gpui::test]
fn direct_remote_project_caches_storage_and_clears_on_repoint(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let config = machines.mac().join("config.toml");
    let base_text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{base_text}\n[projects.direct]\nbackend = \"remote\"\nurl = \"{}\"\nremote_project = \"work\"\n",
            machines.url()
        ),
    )
    .unwrap();
    std::fs::write(
        machines.mac().join("credentials.toml"),
        format!("[projects.direct]\ntoken = \"{TOKEN}\"\n"),
    )
    .unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait("direct remote project synced with storage", |w| {
        w.model().project_snapshot("direct").is_some_and(|p| {
            p.remote
                .as_ref()
                .is_some_and(|r| r.synced_ms.is_some() && r.storage.is_some())
        })
    });
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("direct")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage
        }),
        Some(cadet_sources::StorageKind::Markdown)
    );

    machines.stop();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("offline direct remote project problem", |w| {
        w.model()
            .remote_problem("direct")
            .is_some_and(|p| p.kind == ProblemKind::Unreachable)
    });
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("direct")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage
        }),
        Some(cadet_sources::StorageKind::Markdown)
    );

    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    std::fs::write(
        &config,
        format!(
            "{base_text}\n[projects.direct]\nbackend = \"remote\"\nurl = \"{dead_url}\"\nremote_project = \"work\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        machines.mac().join("credentials.toml"),
        format!("[projects.direct]\ntoken = \"{TOKEN}\"\nurl = \"{dead_url}\"\n"),
    )
    .unwrap();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait(
        "repointed direct remote project clears cached storage",
        |w| {
            w.model()
                .project_snapshot("direct")
                .is_some_and(|p| p.project.url.as_deref() == Some(dead_url.as_str()))
                && w.model()
                    .remote_problem("direct")
                    .is_some_and(|p| p.kind == ProblemKind::Unreachable)
        },
    );
    assert_eq!(
        desk.read(|w| {
            w.model()
                .project_snapshot("direct")
                .unwrap()
                .remote
                .as_ref()
                .unwrap()
                .storage
        }),
        None
    );
}

fn write_direct_project(machines: &Machines, base_text: &str, url: &str) {
    std::fs::write(
        machines.mac().join("config.toml"),
        format!(
            "{base_text}\n[projects.direct]\nbackend = \"remote\"\nurl = \"{url}\"\nremote_project = \"work\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        machines.mac().join("credentials.toml"),
        format!("[projects.direct]\ntoken = \"{TOKEN}\"\nurl = \"{url}\"\n"),
    )
    .unwrap();
}

fn hold_direct_project_read(machines: &Machines, cx: &mut TestAppContext) -> Desk {
    let mut desk = Desk::open(machines, cx);
    desk.wait("the direct project to be read", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("direct")
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|r| r.storage == Some(cadet_sources::StorageKind::Markdown))
    });
    machines.set_mode(Mode::Held);
    let before = machines.requests.load(Ordering::SeqCst);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the read to reach the server", |_| {
        machines.requests.load(Ordering::SeqCst) > before
    });
    desk
}

#[gpui::test]
fn a_direct_project_repointed_during_a_failing_read_reports_its_new_address(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let base_text = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    write_direct_project(&machines, &base_text, &machines.url());
    let mut desk = hold_direct_project_read(&machines, cx);

    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", unused.local_addr().unwrap());
    drop(unused);
    write_direct_project(&machines, &base_text, &dead_url);
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the new address", |w| {
        w.model()
            .project_snapshot("direct")
            .is_some_and(|p| p.project.url.as_deref() == Some(dead_url.as_str()))
    });
    machines.set_mode(Mode::Reject);

    desk.wait("the new address to be reported unreachable", |w| {
        w.model()
            .remote_problem("direct")
            .is_some_and(|p| p.kind == ProblemKind::Unreachable)
    });
    let remote = desk.read(|w| {
        let project = w.model().project_snapshot("direct").unwrap();
        project.remote.clone().unwrap()
    });
    assert_eq!((remote.storage, remote.synced_ms), (None, None));
}

#[gpui::test]
fn a_direct_project_repointed_to_a_healthy_server_during_a_failing_read_is_read_from_it(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let replacement = Machines::new();
    CadetService::new(replacement.studio())
        .create_task("work", draft("only on the new server"), today())
        .unwrap();
    let base_text = std::fs::read_to_string(machines.mac().join("config.toml")).unwrap();
    write_direct_project(&machines, &base_text, &machines.url());
    let mut desk = hold_direct_project_read(&machines, cx);

    write_direct_project(&machines, &base_text, &replacement.url());
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("the new address", |w| {
        w.model()
            .project_snapshot("direct")
            .is_some_and(|p| p.project.url.as_deref() == Some(replacement.url().as_str()))
    });
    machines.set_mode(Mode::Reject);

    desk.wait_task("direct", "only on the new server");
    assert_eq!(desk.read(|w| w.model().remote_problem("direct")), None);
}
