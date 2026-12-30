use crate::support::desk::{Desk, WORK, draft, today};
use crate::support::{Machines, write_project};
use cadet_app::{
    TaskChanges,
    outbox::{Outbox, ProblemResolution},
};
use cadet_core::{FieldValue, Task};
use cadet_desktop::service::{CadetService, CreateDraft, TaskQueue, TaskRef};
use cadet_desktop::views::detail::ExternalConflict;
use cadet_desktop::window::CadetWindow;
use cadet_registry::BackendKind;
use gpui::{
    AnyWindowHandle, AppContext as _, ClipboardItem, Modifiers, Pixels, Size, TestAppContext,
    VisualTestContext, px, size,
};
use gpui_component::Root;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const OWN: &str = "own";
const SHELF: &str = "shelf";

fn ready(desk: &mut Desk) {
    desk.wait("the server’s workflow support", |window| {
        window
            .model()
            .project_snapshot(WORK)
            .and_then(|project| project.remote.as_ref())
            .is_some_and(|remote| matches!(remote.queue, TaskQueue::Ready(_)))
    });
}

fn clipboard_text(desk: &Desk) -> Option<String> {
    desk.cx.read_from_clipboard().and_then(|item| item.text())
}

fn set_clipboard(desk: &Desk, text: &str) {
    desk.cx
        .write_to_clipboard(ClipboardItem::new_string(text.to_owned()));
}

fn type_body(desk: &mut Desk, text: &str) {
    desk.act(|view, window, cx| {
        view.set_detail_body_editing(true, window, cx);
        let editor = view.detail_editor_mut().unwrap();
        let body = editor.body_textarea.clone();
        body.update(cx, |body, cx| body.set_value(text.to_owned(), window, cx));
        editor.body_dirty = text != editor.detail.task.body;
        cx.notify();
    });
}

fn open_sized_desk(
    machines: &Machines,
    window_size: Size<Pixels>,
    cx: &mut TestAppContext,
) -> Desk {
    cx.executor().allow_parking();
    cx.update(gpui_component::init);
    let config = cadet_desktop::DesktopConfig {
        cadet_home: machines.mac(),
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let mut slot = None;
    let window = cx.open_window(window_size, |window, cx| {
        let view = cx.new(|cx| {
            let mut win = CadetWindow::new(config, window, cx);
            win.set_today_override(Some(today()));
            win
        });
        slot = Some(view.clone());
        Root::new(view, window, cx)
    });
    let handle: AnyWindowHandle = window.into();
    let mut desk = Desk {
        view: slot.unwrap(),
        cx: VisualTestContext::from_window(handle, cx),
    };
    desk.wait("the local project", |view| {
        view.model().project_snapshot(OWN).is_some()
    });
    desk
}

fn intern_selector(id: &str) -> &'static str {
    static INTERNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<&'static str>>,
    > = std::sync::OnceLock::new();
    let mut set = INTERNED
        .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
        .lock()
        .unwrap();
    if let Some(&existing) = set.get(id) {
        return existing;
    }
    let leaked: &'static str = Box::leak(id.to_owned().into_boxed_str());
    set.insert(leaked);
    leaked
}

fn assert_button_in_viewport(desk: &mut Desk, id: &str, viewport: Size<Pixels>) {
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    let bounds = desk
        .cx
        .debug_bounds(intern_selector(id))
        .unwrap_or_else(|| panic!("expected `{id}` to be rendered"));
    assert!(
        bounds.size.width > px(0.) && bounds.size.height > px(0.),
        "`{id}` had empty bounds: {bounds:?}"
    );
    assert!(
        bounds.left() >= px(0.)
            && bounds.top() >= px(0.)
            && bounds.right() <= viewport.width
            && bounds.bottom() <= viewport.height,
        "`{id}` bounds {bounds:?} exceeded viewport {viewport:?}"
    );
}

fn has_bounds(desk: &mut Desk, id: &str) -> bool {
    desk.cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    desk.cx.debug_bounds(intern_selector(id)).is_some()
}

fn wait_selector(desk: &mut Desk, what: &str, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        desk.cx.run_until_parked();
        if has_bounds(desk, id) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what} (`{id}`): {}",
            desk.describe()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn own_markdown_file(machines: &Machines) -> PathBuf {
    std::fs::read_dir(machines.root().join(OWN))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .unwrap()
}

fn update_task_on(service: &CadetService, project: &str, uid: &str, changes: TaskChanges) -> Task {
    service
        .change_task(project, uid, changes, &Default::default(), today())
        .unwrap()
        .detail
        .task
}

#[gpui::test]
fn detail_conflict_copies_both_versions_verbatim_and_keeps_reload_and_keep_mine(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let shelf = machines.root().join("shelf.db");
    write_project(&machines.mac(), SHELF, "SHF", BackendKind::LocalDb, &shelf);
    let local = CadetService::new(machines.mac());

    let mine_body = "Line one (mine)\n\n  Indented detail line\nFinal mine line";
    let disk_body = "Line one (disk)\n\n  Indented disk line\nExtra disk line\nFinal disk line";

    for project in [OWN, SHELF] {
        let initial_title = format!("Initial title {project}");
        local
            .create_task(
                project,
                CreateDraft {
                    title: initial_title.clone(),
                    body: "Base paragraph\nSecond line".into(),
                    ..Default::default()
                },
                today(),
            )
            .unwrap();

        let mut desk = Desk::open(&machines, cx);
        let task = desk.wait_task(project, &initial_title);
        desk.open_task(&task);
        type_body(&mut desk, mine_body);

        update_task_on(
            &local,
            project,
            &task.uid,
            TaskChanges {
                body: Some(disk_body.into()),
                ..Default::default()
            },
        );
        desk.act(|view, _, cx| view.request_refresh_project(project, cx));
        wait_selector(
            &mut desk,
            "detail conflict comparison",
            "detail-conflict-other-available",
        );

        desk.click("detail-conflict-copy-mine");
        assert_eq!(
            clipboard_text(&desk).as_deref(),
            Some(mine_body),
            "{project}"
        );
        assert_eq!(desk.toast(), "Copied your version");

        desk.click("detail-conflict-copy-other");
        assert_eq!(
            clipboard_text(&desk).as_deref(),
            Some(disk_body),
            "{project}"
        );
        assert_eq!(desk.toast(), "Copied version on disk");

        desk.click("detail-conflict-reload-btn");
        desk.wait("reload clears conflict", |view| {
            view.detail_editor()
                .is_some_and(|editor| editor.conflict.is_none())
        });
        assert_eq!(
            desk.read(|view| view.detail_editor().unwrap().detail.task.body.clone()),
            disk_body,
            "{project}"
        );

        let mine_keep_body = "Kept local version\nWith second line";
        let disk_second_body = "Another external update\nWith different line";
        type_body(&mut desk, mine_keep_body);
        update_task_on(
            &local,
            project,
            &task.uid,
            TaskChanges {
                body: Some(disk_second_body.into()),
                ..Default::default()
            },
        );
        desk.act(|view, _, cx| view.request_refresh_project(project, cx));
        wait_selector(
            &mut desk,
            "second detail conflict comparison",
            "detail-conflict-other-available",
        );

        desk.click("detail-conflict-copy-other");
        assert_eq!(
            clipboard_text(&desk).as_deref(),
            Some(disk_second_body),
            "{project}"
        );

        desk.click("detail-conflict-keep-btn");
        desk.wait("Keep Mine saves cleanly", |view| {
            view.active_requests() == 0
                && view
                    .detail_editor()
                    .is_some_and(|editor| editor.conflict.is_none() && !editor.is_dirty())
        });
        assert_eq!(
            local
                .load_task_detail(project, &task.uid)
                .unwrap()
                .task
                .body,
            mine_keep_body,
            "{project}"
        );
    }
}

#[gpui::test]
fn detail_conflict_handles_empty_values_and_loading_or_errored_other_version(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let local = CadetService::new(machines.mac());
    let title = "Empty value check";
    local
        .create_task(
            OWN,
            CreateDraft {
                title: title.into(),
                body: "Original body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task(OWN, title);
    desk.open_task(&task);
    type_body(&mut desk, "");

    let disk_body = "Disk kept content\nLine two";
    update_task_on(
        &local,
        OWN,
        &task.uid,
        TaskChanges {
            body: Some(disk_body.into()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| view.request_refresh_project(OWN, cx));
    wait_selector(
        &mut desk,
        "empty-vs-text detail comparison",
        "detail-conflict-other-available",
    );

    set_clipboard(&desk, "keep-existing-clipboard");
    desk.click("detail-conflict-copy-mine");
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("keep-existing-clipboard")
    );

    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(disk_body));

    let mine_draft = "Unsaved local draft\nPreserved while other loads";
    type_body(&mut desk, mine_draft);
    desk.act(|view, _, cx| {
        let editor = view.detail_editor_mut().unwrap();
        editor.conflict = Some(ExternalConflict {
            latest_detail: None,
        });
        editor.conflict_load_error = None;
        editor.conflict_load_gone = false;
        cx.notify();
    });
    wait_selector(&mut desk, "loading state", "detail-conflict-other-loading");

    set_clipboard(&desk, "sentinel-loading");
    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some("sentinel-loading"));

    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_draft));

    desk.act(|view, _, cx| {
        let editor = view.detail_editor_mut().unwrap();
        editor.conflict_load_error = Some("task file disappeared".into());
        cx.notify();
    });
    wait_selector(&mut desk, "error state", "detail-conflict-other-error");

    set_clipboard(&desk, "sentinel-error");
    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some("sentinel-error"));

    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_draft));
}

#[gpui::test]
fn sync_page_conflict_copies_both_versions_handles_missing_server_and_resolves(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);

    let server = CadetService::new(machines.studio());
    let first_title = "Release guide";
    server
        .create_task(
            "work",
            CreateDraft {
                title: first_title.into(),
                body: "Base step 1\nBase step 2".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let task: TaskRef = desk.wait_task(WORK, first_title);

    let server_body = "Base step 1\nServer updated step 2\n  Server step 3";
    let mine_body = "Base step 1\nMy updated step 2\n  My step 3";
    update_task_on(
        &server,
        "work",
        &task.uid,
        TaskChanges {
            title: Some("Release guide (server)".into()),
            body: Some(server_body.into()),
            ..Default::default()
        },
    );

    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                title: Some("Release guide (mine)".into()),
                body: Some(mine_body.into()),
                ..Default::default()
            },
            cx,
        );
    });

    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("remote conflict problem in outbox", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
    });
    let issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
        .unwrap();

    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "server comparison ready",
        &format!("sync-conflict-{}-other-available", issue.id.as_str()),
    );

    let copy_mine = format!("sync-conflict-{}-copy-mine", issue.id.as_str());
    let copy_other = format!("sync-conflict-{}-copy-other", issue.id.as_str());
    desk.click(&copy_mine);
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some(format!("Title: Release guide (mine)\n\nDescription:\n{mine_body}").as_str())
    );
    assert_eq!(desk.toast(), "Copied your version");
    desk.click(&copy_other);
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some(format!("Title: Release guide (server)\n\nDescription:\n{server_body}").as_str())
    );
    assert_eq!(desk.toast(), "Copied server version");

    desk.click(&format!("sync-retry-{}", issue.id.as_str()));
    desk.wait("Use mine settles the remote conflict", |_| {
        queue.waiting_changes().unwrap().is_empty() && queue.problems().unwrap().is_empty()
    });
    let settled = server.load_task_detail("work", &task.uid).unwrap().task;
    assert_eq!(settled.title, "Release guide (mine)");
    assert_eq!(settled.body, mine_body);

    let del_title = "Delete conflict task";
    server
        .create_task(
            "work",
            CreateDraft {
                title: del_title.into(),
                body: "Original text".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.click("sync-back");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let del_ref = desk.wait_task(WORK, del_title);
    let server_kept = "Server added notes\nBefore client deleted";
    update_task_on(
        &server,
        "work",
        &del_ref.uid,
        TaskChanges {
            body: Some(server_kept.into()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| {
        view.request_delete_task(del_ref.clone(), cx);
    });
    desk.wait("delete conflict problem", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.change.task().uid.as_str() == del_ref.uid)
    });
    let del_issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|issue| issue.change.task().uid.as_str() == del_ref.uid)
        .unwrap();

    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "delete conflict comparison ready",
        &format!("sync-conflict-{}-other-available", del_issue.id.as_str()),
    );
    set_clipboard(&desk, "sentinel-delete-mine");
    desk.click(&format!(
        "sync-conflict-{}-copy-mine",
        del_issue.id.as_str()
    ));
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("sentinel-delete-mine")
    );
    desk.click(&format!(
        "sync-conflict-{}-copy-other",
        del_issue.id.as_str()
    ));
    assert_eq!(clipboard_text(&desk).as_deref(), Some(server_kept));
    desk.click(&format!("sync-drop-{}", del_issue.id.as_str()));
    desk.click("sync-confirm-drop");
    desk.wait("dropped delete conflict", |_| {
        queue.problems().unwrap().is_empty()
    });

    let second_title = "Vanishing task";
    server
        .create_task(
            "work",
            CreateDraft {
                title: second_title.into(),
                body: "Initial body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.click("sync-back");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let second_ref = desk.wait_task(WORK, second_title);
    update_task_on(
        &server,
        "work",
        &second_ref.uid,
        TaskChanges {
            body: Some("Server edit before delete".into()),
            ..Default::default()
        },
    );
    desk.open_task(&second_ref);
    let second_mine_body = "My local edit\nStill copyable when server task vanishes";
    type_body(&mut desk, second_mine_body);
    desk.act(|view, window, cx| view.commit_detail_body(true, window, cx));
    desk.wait("second conflict problem", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.change.task().uid.as_str() == second_ref.uid)
    });
    let second_issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|issue| issue.change.task().uid.as_str() == second_ref.uid)
        .unwrap();

    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "second conflict comparison ready",
        &format!("sync-conflict-{}-other-available", second_issue.id.as_str()),
    );

    server
        .delete_task("work", &second_ref.uid, today())
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(
        &mut desk,
        "second conflict server missing",
        &format!("sync-conflict-{}-other-missing", second_issue.id.as_str()),
    );

    set_clipboard(&desk, "sentinel-missing-server");
    desk.click(&format!(
        "sync-conflict-{}-copy-other",
        second_issue.id.as_str()
    ));
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("sentinel-missing-server")
    );
    desk.click(&format!(
        "sync-conflict-{}-copy-mine",
        second_issue.id.as_str()
    ));
    assert_eq!(clipboard_text(&desk).as_deref(), Some(second_mine_body));

    desk.click(&format!("sync-drop-{}", second_issue.id.as_str()));
    desk.click("sync-confirm-drop");
    desk.wait("dropped conflict clears outbox", |_| {
        queue.problems().unwrap().is_empty()
    });
}

#[gpui::test]
fn small_window_keeps_all_conflict_actions_reachable_on_both_surfaces(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let local = CadetService::new(machines.mac());
    local
        .save_source(crate::support::desk::form(&machines), &|_| {})
        .unwrap();
    let server = CadetService::new(machines.studio());
    server
        .create_task("work", draft("Server seed"), today())
        .unwrap();

    let long_base = (1..=40)
        .map(|n| format!("Base line {n:02}: shared project instructions for release prep."))
        .collect::<Vec<_>>()
        .join("\n");
    let long_mine = (1..=40)
        .map(|n| {
            if n == 2 || n == 20 {
                format!("Mine line {n:02}: updated locally with extra verification steps.")
            } else {
                format!("Base line {n:02}: shared project instructions for release prep.")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let long_other = (1..=40)
        .map(|n| {
            if n == 2 || n == 21 {
                format!("Other line {n:02}: updated elsewhere with rollback notes.")
            } else {
                format!("Base line {n:02}: shared project instructions for release prep.")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let local_title = "Long multiline local task";
    local
        .create_task(
            OWN,
            CreateDraft {
                title: local_title.into(),
                body: long_base.clone(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    let remote_title = "Long multiline remote task";
    server
        .create_task(
            "work",
            CreateDraft {
                title: remote_title.into(),
                body: long_base,
                ..Default::default()
            },
            today(),
        )
        .unwrap();

    let viewport = size(px(640.), px(480.));
    let mut desk = open_sized_desk(&machines, viewport, cx);
    desk.wait_synced();
    ready(&mut desk);

    let local_ref = desk.wait_task(OWN, local_title);
    desk.open_task(&local_ref);
    type_body(&mut desk, &long_mine);
    update_task_on(
        &local,
        OWN,
        &local_ref.uid,
        TaskChanges {
            body: Some(long_other.clone()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| view.request_refresh_project(OWN, cx));
    wait_selector(
        &mut desk,
        "small-window detail conflict",
        "detail-conflict-other-available",
    );

    for button in [
        "detail-conflict-reload-btn",
        "detail-conflict-keep-btn",
        "detail-conflict-copy-mine",
        "detail-conflict-copy-other",
    ] {
        assert_button_in_viewport(&mut desk, button, viewport);
    }
    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(long_mine.as_str()));
    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(long_other.as_str()));

    let remote_ref = desk.wait_task(WORK, remote_title);
    update_task_on(
        &server,
        "work",
        &remote_ref.uid,
        TaskChanges {
            body: Some(long_other.clone()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| {
        view.request_triage_update(
            remote_ref.clone(),
            TaskChanges {
                body: Some(long_mine.clone()),
                fields: BTreeMap::new(),
                ..Default::default()
            },
            cx,
        );
    });
    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("small-window sync conflict", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
    });
    let issue = queue.problems().unwrap().remove(0);

    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "small-window sync comparison ready",
        &format!("sync-conflict-{}-other-available", issue.id.as_str()),
    );

    let copy_mine = format!("sync-conflict-{}-copy-mine", issue.id.as_str());
    let copy_other = format!("sync-conflict-{}-copy-other", issue.id.as_str());
    let use_mine = format!("sync-retry-{}", issue.id.as_str());
    let keep_server = format!("sync-drop-{}", issue.id.as_str());
    for button in [&copy_mine, &copy_other, &use_mine, &keep_server] {
        assert_button_in_viewport(&mut desk, button, viewport);
    }

    let bounds = desk.cx.debug_bounds(intern_selector(&copy_other)).unwrap();
    desk.cx
        .simulate_click(bounds.center(), Modifiers::default());
    desk.cx.run_until_parked();
    assert_eq!(clipboard_text(&desk).as_deref(), Some(long_other.as_str()));

    desk.click(&copy_mine);
    assert_eq!(clipboard_text(&desk).as_deref(), Some(long_mine.as_str()));
}

#[gpui::test]
fn remote_detail_conflict_and_custom_field_empty_comparison_work_end_to_end(
    cx: &mut TestAppContext,
) {
    let mut machines = Machines::new();
    let config_file = machines.root().join("work/project.toml");
    let config = std::fs::read_to_string(&config_file).unwrap();
    std::fs::write(
        &config_file,
        format!("{config}\n[[fields]]\nname = \"notes\"\ntype = \"text\"\n"),
    )
    .unwrap();
    machines.stop();
    machines.restart();

    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);
    let task = desk.task(WORK, "first of work");
    let server = CadetService::new(machines.studio());

    desk.open_task(&task);
    desk.type_title("Local title edit");
    let server_notes = "Server custom notes\nLine two";
    update_task_on(
        &server,
        "work",
        &task.uid,
        TaskChanges {
            title: Some("Server title edit".into()),
            fields: BTreeMap::from([("notes".into(), Some(FieldValue::Str(server_notes.into())))]),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(
        &mut desk,
        "remote detail conflict",
        "detail-conflict-other-available",
    );

    desk.click("detail-conflict-copy-mine");
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("Title: Local title edit")
    );
    assert_eq!(desk.toast(), "Copied your version");

    desk.click("detail-conflict-copy-other");
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("Title: Server title edit\n\nnotes:\nServer custom notes\nLine two")
    );
    assert_eq!(desk.toast(), "Copied server version");

    desk.click("detail-conflict-reload-btn");
    desk.wait("remote detail reload clears conflict", |view| {
        view.detail_editor().is_some_and(|editor| {
            editor.conflict.is_none() && editor.detail.task.title == "Server title edit"
        })
    });
}

#[gpui::test]
fn detail_conflict_gates_actions_until_comparison_loads_and_retries_without_auto_resolution(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let local = CadetService::new(machines.mac());
    let title = "Delayed comparison task";
    local
        .create_task(
            OWN,
            CreateDraft {
                title: title.into(),
                body: "Base text".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task(OWN, title);
    desk.open_task(&task);

    let mine_body = "My unsaved draft\nMust survive failed read and retry";
    let disk_body = "External disk text\nMust be seen before choosing";
    type_body(&mut desk, mine_body);
    update_task_on(
        &local,
        OWN,
        &task.uid,
        TaskChanges {
            body: Some(disk_body.into()),
            ..Default::default()
        },
    );

    desk.act(|view, _, cx| {
        let editor = view.detail_editor_mut().unwrap();
        editor.conflict = Some(ExternalConflict {
            latest_detail: None,
        });
        editor.conflict_load_error = None;
        editor.conflict_load_gone = false;
        cx.notify();
    });
    wait_selector(
        &mut desk,
        "delayed detail loading",
        "detail-conflict-other-loading",
    );
    assert!(!has_bounds(&mut desk, "detail-conflict-retry-btn"));
    set_clipboard(&desk, "sentinel-delayed");
    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some("sentinel-delayed"));
    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_body));

    desk.click("detail-conflict-reload-btn");
    desk.click("detail-conflict-keep-btn");
    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor.conflict.is_some()
            && editor.is_dirty()
            && editor.pending_keep_mine.is_none()
            && view.active_requests() == 0
    }));
    assert_eq!(
        local.load_task_detail(OWN, &task.uid).unwrap().task.body,
        disk_body
    );

    // Invalid UTF-8 triggers a real read error on every platform, including root runners.
    let task_file = own_markdown_file(&machines);
    let saved_bytes = std::fs::read(&task_file).unwrap();
    let mut corrupt_bytes = saved_bytes.clone();
    corrupt_bytes.extend_from_slice(&[0xff, 0xfe]);
    std::fs::write(&task_file, &corrupt_bytes).unwrap();

    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(
        &mut desk,
        "detail conflict read error on invalid UTF-8",
        "detail-conflict-other-error",
    );
    assert!(has_bounds(&mut desk, "detail-conflict-retry-btn"));
    assert!(!has_bounds(&mut desk, "detail-conflict-other-missing"));

    set_clipboard(&desk, "sentinel-failed-read");
    desk.click("detail-conflict-copy-other");
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("sentinel-failed-read")
    );
    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_body));

    desk.click("detail-conflict-reload-btn");
    desk.click("detail-conflict-keep-btn");
    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor.conflict.is_some() && editor.is_dirty() && editor.pending_keep_mine.is_none()
    }));

    std::fs::write(&task_file, &saved_bytes).unwrap();
    desk.click("detail-conflict-retry-btn");
    wait_selector(
        &mut desk,
        "detail retry comparison available",
        "detail-conflict-other-available",
    );

    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor.conflict.is_some() && editor.is_dirty()
    }));
    assert_eq!(
        local.load_task_detail(OWN, &task.uid).unwrap().task.body,
        disk_body
    );

    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(disk_body));

    std::fs::write(&task_file, &corrupt_bytes).unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(
        &mut desk,
        "stale shown comparison cleared on subsequent read error",
        "detail-conflict-other-error",
    );
    assert!(has_bounds(&mut desk, "detail-conflict-retry-btn"));
    set_clipboard(&desk, "sentinel-stale-cleared");
    desk.click("detail-conflict-copy-other");
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("sentinel-stale-cleared")
    );
    desk.click("detail-conflict-reload-btn");
    desk.click("detail-conflict-keep-btn");
    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor
            .conflict
            .as_ref()
            .is_some_and(|c| c.latest_detail.is_none())
            && editor.is_dirty()
            && editor.pending_keep_mine.is_none()
    }));

    std::fs::write(&task_file, &saved_bytes).unwrap();
    desk.click("detail-conflict-retry-btn");
    wait_selector(
        &mut desk,
        "recovered after stale-to-error",
        "detail-conflict-other-available",
    );
    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor.conflict.is_some() && editor.is_dirty()
    }));

    desk.click("detail-conflict-keep-btn");
    desk.wait("Keep Mine succeeds after seeing comparison", |view| {
        view.active_requests() == 0
            && view
                .detail_editor()
                .is_some_and(|editor| editor.conflict.is_none() && !editor.is_dirty())
    });
    assert_eq!(
        local.load_task_detail(OWN, &task.uid).unwrap().task.body,
        mine_body
    );

    let final_draft = "Draft after removal on disk";
    type_body(&mut desk, final_draft);
    update_task_on(
        &local,
        OWN,
        &task.uid,
        TaskChanges {
            body: Some("External update right before removal".into()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| view.request_refresh_project(OWN, cx));
    wait_selector(
        &mut desk,
        "conflict shown before removal",
        "detail-conflict-other-available",
    );
    let saved_before_delete = std::fs::read(&task_file).unwrap();
    std::fs::remove_file(&task_file).unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(
        &mut desk,
        "genuine removal recorded on conflict",
        "detail-conflict-other-missing",
    );
    assert!(has_bounds(&mut desk, "detail-conflict-retry-btn"));
    set_clipboard(&desk, "sentinel-removed");
    desk.click("detail-conflict-copy-other");
    assert_eq!(clipboard_text(&desk).as_deref(), Some("sentinel-removed"));
    desk.click("detail-conflict-reload-btn");
    desk.click("detail-conflict-keep-btn");
    desk.click("detail-conflict-copy-mine");
    assert_eq!(clipboard_text(&desk).as_deref(), Some(final_draft));

    std::fs::write(&task_file, &saved_before_delete).unwrap();
    desk.click("detail-conflict-retry-btn");
    wait_selector(
        &mut desk,
        "comparison restored after file returned",
        "detail-conflict-other-available",
    );
    assert!(desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor.conflict.is_some() && editor.is_dirty()
    }));
}

#[gpui::test]
fn remote_detail_conflict_retries_after_server_outage_without_hanging(cx: &mut TestAppContext) {
    for (legacy, label) in [(false, "queued remote"), (true, "direct remote")] {
        let mut machines = if legacy {
            Machines::legacy()
        } else {
            Machines::new()
        };
        let mut desk = Desk::with_source(&machines, cx);
        if !legacy {
            ready(&mut desk);
        }
        let task = desk.wait_task(WORK, "first of work");
        let server = CadetService::new(machines.studio());

        desk.open_task(&task);
        let mine_body = format!("Unsaved draft on {label}");
        let initial_server_body = format!("Initial server edit on {label}");
        let recovered_server_body = format!("Recovered server edit on {label}");
        type_body(&mut desk, &mine_body);
        update_task_on(
            &server,
            "work",
            &task.uid,
            TaskChanges {
                body: Some(initial_server_body.clone()),
                ..Default::default()
            },
        );
        desk.act(|view, _, cx| view.request_refresh_project(WORK, cx));
        if legacy {
            desk.act(|view, _, cx| view.request_refresh_workspace(cx));
        }
        wait_selector(
            &mut desk,
            "remote detail conflict available before outage",
            "detail-conflict-other-available",
        );

        machines.stop();
        if legacy {
            desk.act(|view, _, cx| {
                let editor = view.detail_editor_mut().unwrap();
                editor.conflict = Some(ExternalConflict {
                    latest_detail: None,
                });
                editor.conflict_load_error = Some("server unreachable".into());
                cx.notify();
            });
            desk.click("detail-conflict-retry-btn");
        } else {
            desk.act(|view, _, cx| view.request_refresh_project(WORK, cx));
        }
        wait_selector(
            &mut desk,
            "remote detail conflict cleared to error during outage",
            "detail-conflict-other-error",
        );
        assert!(has_bounds(&mut desk, "detail-conflict-retry-btn"));
        set_clipboard(&desk, "sentinel-remote-outage");
        desk.click("detail-conflict-copy-other");
        assert_eq!(
            clipboard_text(&desk).as_deref(),
            Some("sentinel-remote-outage")
        );
        desk.click("detail-conflict-copy-mine");
        assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_body.as_str()));

        desk.click("detail-conflict-retry-btn");
        wait_selector(
            &mut desk,
            "retry while still offline returns to error",
            "detail-conflict-other-error",
        );
        assert!(has_bounds(&mut desk, "detail-conflict-retry-btn"));

        machines.restart();
        update_task_on(
            &server,
            "work",
            &task.uid,
            TaskChanges {
                body: Some(recovered_server_body.clone()),
                ..Default::default()
            },
        );
        desk.click("detail-conflict-retry-btn");
        wait_selector(
            &mut desk,
            "retry after server restart loads fresh version",
            "detail-conflict-other-available",
        );
        assert!(desk.read(|view| {
            let editor = view.detail_editor().unwrap();
            editor.conflict.is_some() && editor.is_dirty()
        }));
        desk.click("detail-conflict-copy-other");
        assert_eq!(
            clipboard_text(&desk).as_deref(),
            Some(recovered_server_body.as_str())
        );
    }
}

#[gpui::test]
fn sync_page_gates_drop_until_server_value_loads_and_retries_without_auto_resolution(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    ready(&mut desk);

    let server = CadetService::new(machines.studio());
    let title = "Retry sync comparison";
    server
        .create_task(
            "work",
            CreateDraft {
                title: title.into(),
                body: "Base sync body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let task = desk.wait_task(WORK, title);

    let server_body = "Server version\nNeeds to be seen first";
    let mine_body = "Client version\nStays copyable while read fails";
    update_task_on(
        &server,
        "work",
        &task.uid,
        TaskChanges {
            body: Some(server_body.into()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| {
        view.request_triage_update(
            task.clone(),
            TaskChanges {
                body: Some(mine_body.into()),
                ..Default::default()
            },
            cx,
        );
    });

    let queue = Outbox::open(&machines.mac()).unwrap();
    desk.wait("remote conflict problem", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|issue| issue.retry_action == Some(ProblemResolution::UseMine))
    });
    let issue = queue.problems().unwrap().remove(0);

    let avail_selector = format!("sync-conflict-{}-other-available", issue.id.as_str());
    let error_selector = format!("sync-conflict-{}-other-error", issue.id.as_str());
    let missing_selector = format!("sync-conflict-{}-other-missing", issue.id.as_str());
    let retry_load_id = format!("sync-conflict-{}-retry-load", issue.id.as_str());
    let retry_id = format!("sync-retry-{}", issue.id.as_str());
    let drop_id = format!("sync-drop-{}", issue.id.as_str());
    let copy_mine_id = format!("sync-conflict-{}-copy-mine", issue.id.as_str());
    let copy_other_id = format!("sync-conflict-{}-copy-other", issue.id.as_str());

    desk.click("titlebar-sync-status");
    wait_selector(&mut desk, "initial server comparison", &avail_selector);

    // Corrupt SQLite triggers a real read error on every platform, including root runners.
    let index_files = ["index.db", "index.db-wal", "index.db-shm"];
    for name in index_files {
        let path = machines.mac().join(name);
        if path.exists() {
            std::fs::rename(&path, machines.mac().join(format!("{name}.backup"))).unwrap();
        }
    }
    let index_db = machines.mac().join("index.db");
    std::fs::write(&index_db, b"not a sqlite database").unwrap();

    wait_selector(&mut desk, "errored server comparison", &error_selector);
    assert!(has_bounds(&mut desk, &retry_load_id));
    assert!(!has_bounds(&mut desk, &retry_id));

    desk.click(&drop_id);
    assert!(!has_bounds(&mut desk, "sync-confirm-drop"));
    assert_eq!(queue.problems().unwrap().len(), 1);

    set_clipboard(&desk, "sentinel-sync-error");
    desk.click(&copy_other_id);
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("sentinel-sync-error")
    );
    desk.click(&copy_mine_id);
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_body));

    for name in index_files {
        let path = machines.mac().join(name);
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
        let backup = machines.mac().join(format!("{name}.backup"));
        if backup.exists() {
            std::fs::rename(&backup, &path).unwrap();
        }
    }
    desk.click(&retry_load_id);
    wait_selector(&mut desk, "recovered server comparison", &avail_selector);

    assert_eq!(queue.problems().unwrap().len(), 1);
    assert_eq!(
        server
            .load_task_detail("work", &task.uid)
            .unwrap()
            .task
            .body,
        server_body
    );

    desk.click(&copy_other_id);
    assert_eq!(clipboard_text(&desk).as_deref(), Some(server_body));
    assert!(has_bounds(&mut desk, &retry_id));

    desk.click(&drop_id);
    assert!(has_bounds(&mut desk, "sync-confirm-drop"));
    server.delete_task("work", &task.uid, today()).unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    wait_selector(&mut desk, "server comparison missing", &missing_selector);

    desk.click("sync-confirm-drop");
    assert_eq!(queue.problems().unwrap().len(), 1);
    assert!(
        desk.toast().contains("server version changed"),
        "expected refusal toast, got: {}",
        desk.toast()
    );

    desk.click(&copy_mine_id);
    assert_eq!(clipboard_text(&desk).as_deref(), Some(mine_body));
    desk.click(&drop_id);
    assert!(has_bounds(&mut desk, "sync-confirm-drop"));
    desk.click("sync-confirm-drop");
    desk.wait(
        "fresh drop settles after server task is known missing",
        |_| queue.problems().unwrap().is_empty(),
    );

    let kept_title = "Unchanged shown drop";
    server
        .create_task(
            "work",
            CreateDraft {
                title: kept_title.into(),
                body: "Base kept body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.click("sync-back");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let kept_ref = desk.wait_task(WORK, kept_title);
    update_task_on(
        &server,
        "work",
        &kept_ref.uid,
        TaskChanges {
            body: Some("Server unchanged value".into()),
            ..Default::default()
        },
    );
    desk.act(|view, _, cx| {
        view.request_triage_update(
            kept_ref.clone(),
            TaskChanges {
                body: Some("Client draft to discard".into()),
                ..Default::default()
            },
            cx,
        );
    });
    desk.wait("unchanged-shown conflict problem", |_| {
        queue
            .problems()
            .unwrap()
            .iter()
            .any(|problem| problem.change.task().uid.as_str() == kept_ref.uid)
    });
    let kept_issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|problem| problem.change.task().uid.as_str() == kept_ref.uid)
        .unwrap();
    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "unchanged-shown comparison ready",
        &format!("sync-conflict-{}-other-available", kept_issue.id.as_str()),
    );
    desk.click(&format!("sync-drop-{}", kept_issue.id.as_str()));
    assert!(has_bounds(&mut desk, "sync-confirm-drop"));
    desk.click("sync-confirm-drop");
    desk.wait("unchanged shown value drops cleanly", |_| {
        queue.problems().unwrap().is_empty()
    });

    let single_title = "Ordinary single-version drop";
    server
        .create_task(
            "work",
            CreateDraft {
                title: single_title.into(),
                body: "Base single body".into(),
                ..Default::default()
            },
            today(),
        )
        .unwrap();
    desk.click("sync-back");
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    let single_ref = desk.wait_task(WORK, single_title);
    server
        .delete_task("work", &single_ref.uid, today())
        .unwrap();
    desk.act(|view, _, cx| {
        view.request_triage_update(
            single_ref.clone(),
            TaskChanges {
                body: Some("Edit after server delete".into()),
                ..Default::default()
            },
            cx,
        );
    });
    desk.wait("ordinary single-version problem", |_| {
        queue.problems().unwrap().iter().any(|problem| {
            problem.change.task().uid.as_str() == single_ref.uid && problem.retry_action.is_none()
        })
    });
    let single_issue = queue
        .problems()
        .unwrap()
        .into_iter()
        .find(|problem| problem.change.task().uid.as_str() == single_ref.uid)
        .unwrap();
    desk.click("titlebar-sync-status");
    wait_selector(
        &mut desk,
        "single-version card ready",
        &format!("sync-conflict-{}-single", single_issue.id.as_str()),
    );
    desk.click(&format!(
        "sync-conflict-{}-copy-mine",
        single_issue.id.as_str()
    ));
    assert_eq!(
        clipboard_text(&desk).as_deref(),
        Some("Edit after server delete")
    );
    desk.click(&format!("sync-drop-{}", single_issue.id.as_str()));
    assert!(has_bounds(&mut desk, "sync-confirm-drop"));
    desk.click("sync-confirm-drop");
    desk.wait("ordinary single-version drop settles", |_| {
        queue.problems().unwrap().is_empty()
    });
}
