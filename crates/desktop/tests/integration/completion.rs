use crate::support::desk::{BASE, Desk, WORK, draft, find, form, today};
use crate::support::{Machines, Mode};
use cadet_app::outbox::{Outbox, ProblemResolution};
use cadet_core::TaskUid;
use cadet_desktop::service::{CadetService, TaskQueue, TaskRef};
use cadet_desktop::state::NavTarget;
use cadet_desktop::views::leave::LeaveStep;
use cadet_registry::{BackendKind, Project, ProjectRename, Registry};
use gpui::TestAppContext;
use gpui_component::WindowExt as _;
use std::path::Path;
use std::time::Duration;

fn write_workflow_project(home: &Path, root: &Path, id: &str, prefix: &str, workflow: &str) {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("project.toml"),
        format!(
            "[project]\nid = \"{id}\"\nname = \"{id}\"\nprefix = \"{prefix}\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\n{workflow}\n"
        ),
    )
    .unwrap();
    let mut reg = Registry::load_from(home.to_path_buf()).unwrap();
    reg.upsert_project(Project {
        id: id.into(),
        path: Some(dir),
        place: None,
        backend: BackendKind::Markdown,
        url: None,
        remote_project: None,
        token_env: None,
        source: None,
        dirs: vec![],
    });
    reg.save().unwrap();
}

fn wait_dialog_open(desk: &mut Desk) {
    desk.wait("the dialog to open", |w| w.active_requests() == 0);
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    assert!(
        desk.cx.update(|window, cx| window.has_active_dialog(cx)),
        "{}",
        desk.describe()
    );
}

fn wait_dialog_closed(desk: &mut Desk) {
    desk.pass(*gpui_component::dialog::ANIMATION_DURATION);
    assert!(
        !desk.cx.update(|window, cx| window.has_active_dialog(cx)),
        "{}",
        desk.describe()
    );
}

fn task_state(desk: &Desk, project_id: &str, uid: &str) -> String {
    desk.read(|w| {
        w.model()
            .project_snapshot(project_id)
            .unwrap()
            .tasks
            .iter()
            .find(|r| r.summary.uid == uid)
            .unwrap()
            .summary
            .state
            .clone()
    })
}

#[gpui::test]
fn list_and_detail_complete_sole_terminal_and_prompt_for_multiple_terminals(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let home = machines.mac();
    let root = machines.root();
    write_workflow_project(
        &home,
        root,
        "sole",
        "SOLE",
        "states = [\"open\", \"done\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
    );
    write_workflow_project(
        &home,
        root,
        "pref",
        "PREF",
        "states = [\"open\", \"shipped\", \"done\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"done\"]",
    );
    write_workflow_project(
        &home,
        root,
        "multi",
        "MUL",
        "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
    );
    write_workflow_project(
        &home,
        root,
        "zero",
        "ZER",
        "states = [\"open\", \"active\"]\ninitial = \"open\"\nterminal = []",
    );

    let svc = CadetService::new(home);
    let sole_list = svc
        .create_task("sole", draft("Sole in list"), today())
        .unwrap()
        .created;
    let sole_detail = svc
        .create_task("sole", draft("Sole in detail"), today())
        .unwrap()
        .created;
    let pref_task = svc
        .create_task("pref", draft("Prefer done"), today())
        .unwrap()
        .created;
    let multi_list = svc
        .create_task("multi", draft("Multi in list"), today())
        .unwrap()
        .created;
    let multi_detail = svc
        .create_task("multi", draft("Multi in detail"), today())
        .unwrap()
        .created;
    let zero_task = svc
        .create_task("zero", draft("Zero terminal"), today())
        .unwrap()
        .created;

    let mut desk = Desk::open(&machines, cx);
    desk.wait("all synthetic projects", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && ["sole", "pref", "multi", "zero"]
                .iter()
                .all(|id| w.model().project_snapshot(id).is_some())
    });

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("sole".into()), window, cx);
        w.select_task_row(sole_list.clone(), false, window, cx);
    });
    desk.keys("x");
    desk.wait("sole list task closed", |w| {
        w.model()
            .project_snapshot("sole")
            .unwrap()
            .tasks
            .iter()
            .find(|r| r.summary.uid == sole_list.uid)
            .is_some_and(|r| r.summary.state == "closed" && r.is_terminal)
    });

    desk.open_task(&sole_detail);
    desk.keys("x");
    desk.wait("sole detail task closed", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.task.state == "closed")
    });
    desk.keys("cmd-z");
    desk.wait("sole detail task undone back to open", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.state == "open")
    });
    desk.keys("x");
    desk.wait("sole detail task closed again", |w| {
        w.detail_editor()
            .is_some_and(|e| e.detail.task.state == "closed")
    });
    desk.keys("escape");

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("pref".into()), window, cx);
        w.select_task_row(pref_task.clone(), false, window, cx);
    });
    desk.keys("x");
    desk.wait("pref task completed to done", |w| {
        w.model()
            .project_snapshot("pref")
            .unwrap()
            .tasks
            .iter()
            .find(|r| r.summary.uid == pref_task.uid)
            .is_some_and(|r| r.summary.state == "done")
    });

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("multi".into()), window, cx);
        w.select_task_row(multi_list.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.keys("escape");
    wait_dialog_closed(&mut desk);
    assert_eq!(task_state(&desk, "multi", &multi_list.uid), "open");

    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.keys("tab tab enter");
    wait_dialog_closed(&mut desk);
    assert_eq!(task_state(&desk, "multi", &multi_list.uid), "open");

    desk.click(&format!("task-status-multi-{}", multi_list.uid));
    wait_dialog_open(&mut desk);
    desk.click("terminal-picker-cancel");
    wait_dialog_closed(&mut desk);
    assert_eq!(task_state(&desk, "multi", &multi_list.uid), "open");

    desk.click(&format!("task-status-multi-{}", multi_list.uid));
    wait_dialog_open(&mut desk);
    desk.keys("tab tab shift-tab enter");
    wait_dialog_closed(&mut desk);
    desk.wait("multi list task moved to wontfix via tab navigation", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("multi")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == multi_list.uid)
                .is_some_and(|r| r.summary.state == "wontfix" && r.is_terminal)
    });
    desk.keys("cmd-z");
    desk.wait("multi list task undone back to open", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("multi")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == multi_list.uid)
                .is_some_and(|r| r.summary.state == "open" && !r.is_terminal)
    });

    desk.click(&format!("task-status-multi-{}", multi_list.uid));
    wait_dialog_open(&mut desk);
    desk.keys("j");
    desk.keys("enter");
    wait_dialog_closed(&mut desk);
    desk.wait("multi list task moved to wontfix", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("multi")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == multi_list.uid)
                .is_some_and(|r| r.summary.state == "wontfix" && r.is_terminal)
    });

    desk.open_task(&multi_detail);
    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.click("terminal-opt-shipped");
    wait_dialog_closed(&mut desk);
    desk.wait("multi detail task moved to shipped", |w| {
        w.active_requests() == 0
            && w.detail_editor()
                .is_some_and(|e| e.detail.task.state == "shipped")
    });
    desk.keys("escape");

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("zero".into()), window, cx);
        w.select_task_row(zero_task.clone(), false, window, cx);
    });
    desk.keys("x");
    desk.wait("zero terminal explanation toast", |w| {
        w.model()
            .transient_toast
            .as_deref()
            .is_some_and(|t| t.contains("no terminal state") && t.contains("unavailable"))
    });
    assert_eq!(task_state(&desk, "zero", &zero_task.uid), "open");
}

#[gpui::test]
fn multi_terminal_chooser_preserves_transitions_and_open_subtask_force_confirmation(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let home = machines.mac();
    let root = machines.root();
    write_workflow_project(
        &home,
        root,
        "gated",
        "GAT",
        "states = [\"todo\", \"doing\", \"shipped\", \"wontfix\"]\ninitial = \"todo\"\nterminal = [\"shipped\", \"wontfix\"]\n\
         [workflow.transitions]\ntodo = [\"doing\", \"shipped\"]\ndoing = [\"shipped\", \"wontfix\"]",
    );

    let svc = CadetService::new(home);
    let parent = svc
        .create_task("gated", draft("Parent task"), today())
        .unwrap()
        .created;
    let mut child_draft = draft("Open child");
    child_draft.parent = Some(TaskUid::parse(&parent.uid).unwrap());
    svc.create_task("gated", child_draft, today()).unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait("gated project", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && w.model().project_snapshot("gated").is_some()
    });
    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("gated".into()), window, cx);
        w.select_task_row(parent.clone(), false, window, cx);
    });

    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.click("terminal-opt-wontfix");
    desk.wait("transition refusal toast", |w| {
        w.active_requests() == 0
            && w.model()
                .transient_toast
                .as_deref()
                .is_some_and(|t| t.contains("todo") && t.contains("wontfix"))
    });
    assert_eq!(task_state(&desk, "gated", &parent.uid), "todo");

    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.click("terminal-opt-shipped");
    wait_dialog_open(&mut desk);
    desk.click("close-anyway");
    desk.wait("forced parent closed into shipped", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("gated")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == parent.uid)
                .is_some_and(|r| r.summary.state == "shipped" && r.is_terminal)
    });
}

#[gpui::test]
fn legacy_direct_remote_completion_handles_sole_terminal_and_multi_terminal_choice(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::legacy();
    std::fs::write(
        machines.root().join("work/project.toml"),
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]\n",
    )
    .unwrap();
    std::fs::write(
        machines.root().join("base.toml"),
        "[project]\nid = \"base\"\nname = \"base\"\nprefix = \"BAS\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n",
    )
    .unwrap();
    machines.stop();
    machines.restart();

    let server_svc = CadetService::new(machines.studio());
    server_svc
        .create_task("work", draft("Remote sole"), today())
        .unwrap();
    server_svc
        .create_task("base", draft("Remote multi"), today())
        .unwrap();

    let mac_svc = CadetService::new(machines.mac());
    mac_svc.save_source(form(&machines), &|_| {}).unwrap();
    let mut desk = Desk::open_app(&machines, cx);
    desk.wait_synced();
    let work_task: TaskRef = desk.task(WORK, "Remote sole");
    let base_task: TaskRef = desk.task(BASE, "Remote multi");

    machines.set_mode(Mode::Held);
    desk.act(|w, _, cx| {
        w.request_complete_task(work_task.clone(), cx);
        w.request_complete_task(base_task.clone(), cx);
    });
    desk.keys("cmd-q");
    for _ in 0..40 {
        desk.pass(Duration::from_millis(100));
        let waiting = desk.view.read_with(&desk.cx, |w, cx| {
            w.leave_dialog()
                .is_some_and(|view| matches!(view.read(cx).step(), LeaveStep::Waiting { .. }))
        });
        if waiting {
            break;
        }
    }
    assert!(desk.view.read_with(&desk.cx, |w, cx| {
        w.leave_dialog()
            .is_some_and(|view| matches!(view.read(cx).step(), LeaveStep::Waiting { .. }))
    }));

    machines.set_mode(Mode::Serve);
    wait_dialog_open(&mut desk);
    assert!(desk.read(|w| w.leave_dialog().is_none()));
    assert!(machines.work_files()[0].contains("state: closed"));

    desk.click("terminal-opt-wontfix");
    desk.wait("remote multi completed into wontfix", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot(BASE)
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == base_task.uid)
                .is_some_and(|r| r.summary.state == "wontfix" && r.is_terminal)
    });
}

#[gpui::test]
fn desktop_completion_rechecks_terminal_membership_across_chooser_and_close_confirm(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let home = machines.mac();
    let root = machines.root();
    write_workflow_project(
        &home,
        root,
        "multi",
        "MUL",
        "states = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
    );

    let svc = CadetService::new(home);
    let chooser_task = svc
        .create_task("multi", draft("Chooser task"), today())
        .unwrap()
        .created;
    let parent_task = svc
        .create_task("multi", draft("Parent confirm task"), today())
        .unwrap()
        .created;
    let mut child_draft = draft("Open child");
    child_draft.parent = Some(TaskUid::parse(&parent_task.uid).unwrap());
    svc.create_task("multi", child_draft, today()).unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait("multi project loaded", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && w.model().project_snapshot("multi").is_some()
    });
    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("multi".into()), window, cx);
        w.select_task_row(chooser_task.clone(), false, window, cx);
    });

    desk.keys("x");
    wait_dialog_open(&mut desk);
    let config_path = root.join("multi/project.toml");
    std::fs::write(
        &config_path,
        "[project]\nid = \"multi\"\nname = \"multi\"\nprefix = \"MUL\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"wontfix\"]\n",
    )
    .unwrap();
    desk.click("terminal-opt-shipped");
    wait_dialog_closed(&mut desk);
    desk.wait("chooser demoted state refused", |w| {
        w.active_requests() == 0
            && w.model()
                .transient_toast
                .as_deref()
                .is_some_and(|t| t.contains("not a terminal state"))
    });
    assert_eq!(task_state(&desk, "multi", &chooser_task.uid), "open");
    assert_eq!(
        svc.load_task_detail("multi", &chooser_task.uid)
            .unwrap()
            .task
            .state,
        "open"
    );

    desk.act(|w, _, cx| w.request_move_task(chooser_task.clone(), "shipped".into(), cx));
    desk.wait("ordinary move to demoted state still succeeds", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("multi")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == chooser_task.uid)
                .is_some_and(|r| r.summary.state == "shipped" && !r.is_terminal)
    });

    desk.act(|w, window, cx| {
        w.select_task_row(parent_task.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    std::fs::write(
        &config_path,
        "[project]\nid = \"multi\"\nname = \"multi\"\nprefix = \"MUL\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"archived\"]\n",
    )
    .unwrap();
    desk.click("close-anyway");
    wait_dialog_closed(&mut desk);
    desk.wait("close-anyway demoted state refused", |w| {
        w.active_requests() == 0
            && w.model()
                .transient_toast
                .as_deref()
                .is_some_and(|t| t.contains("not a terminal state"))
    });
    assert_eq!(task_state(&desk, "multi", &parent_task.uid), "open");
    assert_eq!(
        svc.load_task_detail("multi", &parent_task.uid)
            .unwrap()
            .task
            .state,
        "open"
    );

    desk.act(|w, _, cx| w.request_move_task(parent_task.clone(), "wontfix".into(), cx));
    desk.wait("ordinary move to demoted wontfix succeeds", |w| {
        w.active_requests() == 0
            && w.model()
                .project_snapshot("multi")
                .unwrap()
                .tasks
                .iter()
                .find(|r| r.summary.uid == parent_task.uid)
                .is_some_and(|r| r.summary.state == "wontfix" && !r.is_terminal)
    });
}

#[gpui::test]
fn outbox_queued_completion_preserves_terminal_intent_when_option_is_demoted(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let work_config = machines.root().join("work/project.toml");
    std::fs::write(
        &work_config,
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n",
    )
    .unwrap();
    machines.stop();
    machines.restart();

    let server_svc = CadetService::new(machines.studio());
    let chooser_created = server_svc
        .create_task("work", draft("Queued chooser"), today())
        .unwrap()
        .created;
    let parent_created = server_svc
        .create_task("work", draft("Queued parent"), today())
        .unwrap()
        .created;

    let mac_svc = CadetService::new(machines.mac());
    mac_svc.save_source(form(&machines), &|_| {}).unwrap();
    let mut desk = Desk::open_app(&machines, cx);
    desk.wait("outbox ready on remote work project", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && w.model()
                .project_snapshot(WORK)
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|remote| matches!(remote.queue, TaskQueue::Ready(_)))
    });
    let chooser_task = desk.task(WORK, "Queued chooser");
    let parent_task = desk.task(WORK, "Queued parent");

    machines.stop();
    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project(WORK.into()), window, cx);
        w.select_task_row(chooser_task.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    desk.click("terminal-opt-shipped");
    wait_dialog_closed(&mut desk);
    desk.wait("queued completion stored in outbox", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .waiting_changes()
            .unwrap()
            .len()
            == 1
    });

    std::fs::write(
        &work_config,
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"wontfix\"]\n",
    )
    .unwrap();
    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("outbox refused demoted terminal choice", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.reason.contains("not a terminal state"))
    });
    desk.wait("cache updated with demoted workflow", |w| {
        w.active_requests() == 0
            && w.model().project_snapshot(WORK).is_some_and(|p| {
                p.config
                    .as_ref()
                    .is_some_and(|cfg| cfg.workflow.terminal == ["wontfix"])
                    && p.remote
                        .as_ref()
                        .is_some_and(|r| !r.queue.waiting(&chooser_task.uid))
            })
            && w.model()
                .detail_row(&chooser_task)
                .is_some_and(|r| r.summary.state == "open")
    });
    assert_eq!(
        server_svc
            .load_task_detail("work", &chooser_created.uid)
            .unwrap()
            .task
            .state,
        "open"
    );

    let demoted_issue = Outbox::open(&machines.mac())
        .unwrap()
        .problems()
        .unwrap()
        .remove(0);
    Outbox::open(&machines.mac())
        .unwrap()
        .resolve(&demoted_issue.id, ProblemResolution::Drop)
        .unwrap();

    machines.stop();
    desk.act(|w, _, cx| w.request_move_task(chooser_task.clone(), "shipped".into(), cx));
    desk.wait("ordinary queued move stored", |w| {
        w.active_requests() == 0
            && Outbox::open(&machines.mac())
                .unwrap()
                .waiting_changes()
                .unwrap()
                .len()
                == 1
    });
    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("ordinary queued move to demoted state synced", |_| {
        server_svc
            .load_task_detail("work", &chooser_created.uid)
            .unwrap()
            .task
            .state
            == "shipped"
    });

    let mut child_draft = draft("Server unseen child");
    child_draft.parent = Some(TaskUid::parse(&parent_created.uid).unwrap());
    server_svc
        .create_task("work", child_draft, today())
        .unwrap();

    desk.act(|w, _, cx| w.request_complete_task(parent_task.clone(), cx));
    desk.wait("server close-anyway problem recorded", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::CloseAnyway))
    });
    let close_issue = Outbox::open(&machines.mac())
        .unwrap()
        .problems()
        .unwrap()
        .remove(0);

    machines.stop();
    Outbox::open(&machines.mac())
        .unwrap()
        .resolve(&close_issue.id, ProblemResolution::CloseAnyway)
        .unwrap();
    std::fs::write(
        &work_config,
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\", \"archived\"]\ninitial = \"open\"\nterminal = [\"archived\"]\n",
    )
    .unwrap();
    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait("close-anyway retry refused after terminal demotion", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.reason.contains("not a terminal state"))
    });
    assert_eq!(
        server_svc
            .load_task_detail("work", &parent_created.uid)
            .unwrap()
            .task
            .state,
        "open"
    );
}

#[gpui::test]
fn local_completion_displays_optimistically_and_rolls_back_on_refusal(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let home = machines.mac();
    let root = machines.root();
    write_workflow_project(
        &home,
        root,
        "sole",
        "SOL",
        "states = [\"open\", \"done\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]",
    );
    write_workflow_project(
        &home,
        root,
        "multi",
        "MUL",
        "states = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]",
    );
    write_workflow_project(
        &home,
        root,
        "gated",
        "GAT",
        "states = [\"todo\", \"doing\", \"closed\"]\ninitial = \"todo\"\nterminal = [\"closed\"]\n\
         [workflow.transitions]\ntodo = [\"doing\"]\ndoing = [\"closed\"]",
    );

    let svc = CadetService::new(home.clone());
    let sole_ok = svc
        .create_task("sole", draft("Immediate sole"), today())
        .unwrap()
        .created;
    let sole_stale = svc
        .create_task("sole", draft("Stale sole"), today())
        .unwrap()
        .created;
    let multi_ok = svc
        .create_task("multi", draft("Chosen ok"), today())
        .unwrap()
        .created;
    let multi_demoted = svc
        .create_task("multi", draft("Chosen demoted"), today())
        .unwrap()
        .created;
    let gated_todo = svc
        .create_task("gated", draft("Forbidden transition"), today())
        .unwrap()
        .created;
    let gated_parent = svc
        .create_task("gated", draft("Parent with child"), today())
        .unwrap()
        .created;
    svc.move_task("gated", &gated_parent.uid, "doing", today())
        .unwrap();
    let mut child = draft("Open child");
    child.parent = Some(TaskUid::parse(&gated_parent.uid).unwrap());
    svc.create_task("gated", child, today()).unwrap();

    let reg = Registry::load_from(home).unwrap();
    let sole_project = reg.find("sole").unwrap().clone();
    let multi_project = reg.find("multi").unwrap().clone();

    let mut desk = Desk::open(&machines, cx);
    desk.wait("local projects loaded", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && ["sole", "multi", "gated"]
                .iter()
                .all(|id| w.model().project_snapshot(id).is_some())
    });

    let lock = reg.lock_tasks(&sole_project, |_| {}).unwrap();
    desk.act(|w, _, cx| {
        w.request_complete_task(sole_ok.clone(), cx);
        assert!(w.active_requests() > 0);
        let row = w.model().detail_row(&sole_ok).unwrap();
        assert_eq!(row.summary.state, "closed");
        assert!(row.is_terminal);
    });
    drop(lock);
    desk.wait("sole optimistic write persisted", |w| {
        w.active_requests() == 0
            && w.model()
                .detail_row(&sole_ok)
                .is_some_and(|r| r.summary.state == "closed" && r.is_terminal)
    });
    assert_eq!(
        svc.load_task_detail("sole", &sole_ok.uid)
            .unwrap()
            .task
            .state,
        "closed"
    );

    std::fs::write(
        root.join("sole/project.toml"),
        "[project]\nid = \"sole\"\nname = \"sole\"\nprefix = \"SOL\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"done\", \"closed\"]\ninitial = \"open\"\nterminal = [\"closed\"]\n[workflow.transitions]\nopen = [\"done\"]\ndone = [\"closed\"]\n",
    )
    .unwrap();
    let lock = reg.lock_tasks(&sole_project, |_| {}).unwrap();
    desk.act(|w, _, cx| {
        w.request_complete_task(sole_stale.clone(), cx);
        assert!(w.active_requests() > 0);
        assert_eq!(
            w.model().detail_row(&sole_stale).unwrap().summary.state,
            "closed"
        );
    });
    drop(lock);
    desk.wait("stale sole refusal rolled back optimistic state", |w| {
        w.active_requests() == 0
            && w.model()
                .transient_toast
                .as_deref()
                .is_some_and(|t| t.contains("open") && t.contains("closed"))
    });
    assert_eq!(task_state(&desk, "sole", &sole_stale.uid), "open");
    assert_eq!(
        svc.load_task_detail("sole", &sole_stale.uid)
            .unwrap()
            .task
            .state,
        "open"
    );

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project("multi".into()), window, cx);
        w.select_task_row(multi_ok.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    let lock = reg.lock_tasks(&multi_project, |_| {}).unwrap();
    desk.click("terminal-opt-shipped");
    assert!(desk.read(|w| w.active_requests() > 0));
    assert_eq!(task_state(&desk, "multi", &multi_ok.uid), "shipped");
    drop(lock);
    wait_dialog_closed(&mut desk);
    desk.wait("chosen terminal write persisted", |w| {
        w.active_requests() == 0
            && w.model()
                .detail_row(&multi_ok)
                .is_some_and(|r| r.summary.state == "shipped" && r.is_terminal)
    });
    assert_eq!(
        svc.load_task_detail("multi", &multi_ok.uid)
            .unwrap()
            .task
            .state,
        "shipped"
    );

    desk.act(|w, window, cx| {
        w.select_task_row(multi_demoted.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    std::fs::write(
        root.join("multi/project.toml"),
        "[project]\nid = \"multi\"\nname = \"multi\"\nprefix = \"MUL\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"wontfix\"]\n",
    )
    .unwrap();
    let lock = reg.lock_tasks(&multi_project, |_| {}).unwrap();
    desk.click("terminal-opt-shipped");
    assert!(desk.read(|w| w.active_requests() > 0));
    assert_eq!(task_state(&desk, "multi", &multi_demoted.uid), "shipped");
    drop(lock);
    wait_dialog_closed(&mut desk);
    desk.wait(
        "demoted terminal refusal rolled back optimistic state",
        |w| {
            w.active_requests() == 0
                && w.model()
                    .transient_toast
                    .as_deref()
                    .is_some_and(|t| t.contains("not a terminal state"))
        },
    );
    assert_eq!(task_state(&desk, "multi", &multi_demoted.uid), "open");
    assert_eq!(
        svc.load_task_detail("multi", &multi_demoted.uid)
            .unwrap()
            .task
            .state,
        "open"
    );

    desk.act(|w, _, cx| {
        w.request_complete_task(gated_todo.clone(), cx);
        assert_eq!(
            w.model().detail_row(&gated_todo).unwrap().summary.state,
            "todo"
        );
    });
    desk.wait("cached transition refusal toast", |w| {
        w.active_requests() == 0
            && w.model()
                .transient_toast
                .as_deref()
                .is_some_and(|t| t.contains("todo") && t.contains("closed"))
    });
    assert_eq!(task_state(&desk, "gated", &gated_todo.uid), "todo");

    desk.act(|w, _, cx| {
        w.request_complete_task(gated_parent.clone(), cx);
        assert_eq!(
            w.model().detail_row(&gated_parent).unwrap().summary.state,
            "doing"
        );
    });
    wait_dialog_open(&mut desk);
    desk.click("close-cancel");
    wait_dialog_closed(&mut desk);
    assert_eq!(task_state(&desk, "gated", &gated_parent.uid), "doing");
}

#[gpui::test]
fn offline_created_task_completes_through_multi_terminal_picker_before_numbering(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let work_config = machines.root().join("work/project.toml");
    std::fs::write(
        &work_config,
        "[project]\nid = \"work\"\nname = \"work\"\nprefix = \"WRK\"\n\n[tasks]\nmatch = \"frontmatter\"\n\n[workflow]\nstates = [\"open\", \"shipped\", \"wontfix\"]\ninitial = \"open\"\nterminal = [\"shipped\", \"wontfix\"]\n",
    )
    .unwrap();
    machines.stop();
    machines.restart();

    let server_svc = CadetService::new(machines.studio());
    server_svc
        .create_task("work", draft("Renamed numbered task"), today())
        .unwrap();

    let mac_svc = CadetService::new(machines.mac());
    mac_svc.save_source(form(&machines), &|_| {}).unwrap();
    let mut reg = Registry::load_from(machines.mac()).unwrap();
    reg.update(|reg| {
        reg.put_rename(
            WORK,
            &ProjectRename {
                prefix: Some("REL".into()),
                name: None,
            },
        )
    })
    .unwrap();

    let mut desk = Desk::open_app(&machines, cx);
    desk.wait("outbox ready on renamed multi-terminal project", |w| {
        w.model().workspace_loaded
            && w.active_requests() == 0
            && w.model()
                .project_snapshot(WORK)
                .and_then(|p| p.remote.as_ref())
                .is_some_and(|remote| matches!(remote.queue, TaskQueue::Ready(_)))
    });
    let numbered = desk.task(WORK, "Renamed numbered task");
    assert_eq!(numbered.key.to_string(), "REL-1");

    desk.act(|w, window, cx| {
        w.select_nav(NavTarget::Project(WORK.into()), window, cx);
        w.select_task_row(numbered.clone(), false, window, cx);
    });
    desk.keys("x");
    wait_dialog_open(&mut desk);
    assert!(
        desk.cx
            .debug_bounds("terminal-picker-prompt-REL-1")
            .is_some()
    );
    desk.keys("escape");
    wait_dialog_closed(&mut desk);

    machines.stop();
    let mut created = None;
    desk.act(|w, window, cx| {
        w.request_create_task(WORK.into(), draft("Offline multi task"), cx);
        let task = find(w, WORK, "Offline multi task").expect("created task visible offline");
        assert_eq!(task.key.number, 0);
        w.select_task_row(task.clone(), false, window, cx);
        created = Some(task);
    });
    let created = created.unwrap();

    desk.keys("x");
    wait_dialog_open(&mut desk);
    assert!(
        desk.cx
            .debug_bounds("terminal-picker-prompt-this task")
            .is_some()
    );
    assert!(
        desk.cx
            .debug_bounds("terminal-picker-prompt-REL-0")
            .is_none()
    );
    assert!(
        desk.cx
            .debug_bounds("terminal-picker-prompt-WRK-0")
            .is_none()
    );
    desk.click("terminal-opt-wontfix");
    wait_dialog_closed(&mut desk);
    assert_eq!(task_state(&desk, WORK, &created.uid), "wontfix");
    desk.wait("offline create and completion queued in outbox", |_| {
        Outbox::open(&machines.mac())
            .unwrap()
            .waiting_changes()
            .unwrap()
            .len()
            == 2
    });

    machines.restart();
    desk.act(|w, _, cx| w.request_refresh_workspace(cx));
    desk.wait(
        "offline created task numbered and completed on server",
        |_| {
            server_svc
                .load_task_detail("work", &created.uid)
                .ok()
                .is_some_and(|detail| detail.task.key.number > 0 && detail.task.state == "wontfix")
        },
    );
    assert_eq!(
        server_svc
            .load_task_detail("work", &created.uid)
            .unwrap()
            .task
            .state,
        "wontfix"
    );
}
