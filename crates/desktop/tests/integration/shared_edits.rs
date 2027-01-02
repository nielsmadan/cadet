use crate::support::desk::{BASE, Desk, WORK, form, today};
use crate::support::{Machines, write_project};
use cadet_app::TaskChanges;
use cadet_app::outbox::Outbox;
use cadet_core::{Priority, Task};
use cadet_desktop::service::{CadetService, CreateDraft, TaskRef};
use cadet_desktop::shortcuts::WindowCommand;
use cadet_registry::BackendKind;
use gpui::TestAppContext;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

const OWN: &str = "own";
// A local-db project on the mac, where nothing announces what others write.
const SHELF: &str = "shelf";

struct Shared {
    machines: Machines,
    desk: Desk,
}

impl Shared {
    fn open(cx: &mut TestAppContext) -> Self {
        let machines = Machines::new();
        let shelf = machines.root().join("shelf.db");
        write_project(&machines.mac(), SHELF, "SHF", BackendKind::LocalDb, &shelf);
        CadetService::new(machines.mac())
            .save_source(form(&machines), &|_| {})
            .unwrap();
        for project in [OWN, SHELF, WORK, BASE] {
            let draft = CreateDraft {
                title: "shared task".into(),
                body: "first line".into(),
                tags: vec!["old".into(), "keep".into()],
                ..Default::default()
            };
            let (service, id) = writer(&machines, project);
            service.create_task(id, draft, today()).unwrap();
        }
        let mut desk = Desk::open(&machines, cx);
        desk.wait_synced();
        Self { machines, desk }
    }

    fn open_task(&mut self, project: &str) -> TaskRef {
        let task = self.desk.task(project, "shared task");
        self.desk.open_task(&task);
        task
    }

    fn stored(&self, project: &str, task: &TaskRef) -> Task {
        let (service, id) = writer(&self.machines, project);
        service.load_task_detail(id, &task.uid).unwrap().task
    }

    fn tags(&self, project: &str, task: &TaskRef) -> Vec<String> {
        let mut tags = self.stored(project, task).tags;
        tags.sort();
        tags
    }

    // As an agent on the machine that keeps the task would, unseen by the app.
    fn tag_elsewhere(&self, project: &str, task: &TaskRef, tag: &str) {
        let (service, id) = writer(&self.machines, project);
        add_tag(&service, id, &task.uid, tag);
    }

    fn settle(&mut self) {
        self.desk.wait("the answers", |w| w.active_requests() == 0);
    }

    fn sync(&mut self) {
        self.settle();
        let queue = Outbox::open(&self.machines.mac()).unwrap();
        self.desk.wait("the changes to reach the server", |_| {
            queue.waiting_changes().unwrap().is_empty()
        });
        assert!(queue.problems().unwrap().is_empty());
    }

    // Another program changes the body right after Cadet has written `marker` to the file and
    // before Cadet reads it back: the hook runs when Cadet records its write.
    fn change_body_after_a_write_of(&self, marker: &str) {
        let folder = self.machines.root().join("own");
        let file = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "md"))
            .unwrap();
        let hooks = repository(&self.machines.mac().join("repos")).join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join("reference-transaction");
        let script = format!(
            "#!/bin/sh\nfile='{file}'\n[ \"$1\" = committed ] || exit 0\n\
             grep -q '{marker}' \"$file\" || exit 0\n\
             sed 's/^first line$/first line, extended/' \"$file\" > \"$0.txt\"\n\
             cat \"$0.txt\" > \"$file\"\n",
            file = file.display(),
        );
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn type_body(&mut self, text: &str) {
        self.desk.act(|w, window, cx| {
            w.set_detail_body_editing(true, window, cx);
            let body = w.detail_editor().unwrap().body_textarea.clone();
            body.update(cx, |body, cx| body.focus(window, cx));
        });
        self.desk.cx.simulate_keystrokes("cmd-a");
        self.desk.cx.simulate_input(text);
        self.desk.cx.run_until_parked();
    }

    fn typed_body(&mut self) -> String {
        let view = self.desk.view.clone();
        self.desk.cx.update(|_, cx| {
            let body = &view.read(cx).detail_editor().unwrap().body_textarea;
            body.read(cx).value().to_string()
        })
    }

    fn is_in_conflict(&self) -> bool {
        self.desk
            .read(|w| w.detail_editor().unwrap().conflict.is_some())
    }

    fn save_body(&mut self) {
        self.desk
            .act(|w, window, cx| w.commit_detail_body(true, window, cx));
        self.settle();
    }
}

// The service of the machine that keeps the project, and the project's name there.
fn writer<'a>(machines: &Machines, project: &'a str) -> (CadetService, &'a str) {
    match project {
        WORK => (CadetService::new(machines.studio()), "work"),
        BASE => (CadetService::new(machines.studio()), "base"),
        own => (CadetService::new(machines.mac()), own),
    }
}

fn add_tag(service: &CadetService, project: &str, uid: &str, tag: &str) {
    let detail = service.load_task_detail(project, uid).unwrap();
    let changes = TaskChanges {
        tags: Some([detail.task.tags, vec![tag.into()]].concat()),
        ..Default::default()
    };
    service
        .update_task(project, uid, &detail.revision, changes, today())
        .unwrap();
}

fn repository(folder: &Path) -> PathBuf {
    let entries = std::fs::read_dir(folder).unwrap();
    let mut folders = entries.map(|entry| entry.unwrap().path());
    folders
        .find(|path| path.join("HEAD").exists())
        .expect("the history of the project")
}

#[gpui::test]
fn removing_a_tag_keeps_the_ones_others_added(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    for project in [OWN, SHELF, WORK, BASE] {
        let task = shared.open_task(project);
        shared.tag_elsewhere(project, &task, "agent");

        shared.desk.act(|w, _, cx| w.remove_detail_tag("old", cx));
        shared.sync();

        assert_eq!(shared.tags(project, &task), ["agent", "keep"], "{project}");
    }
}

#[gpui::test]
fn the_tag_picker_keeps_the_ones_others_added(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    for project in [OWN, SHELF, WORK, BASE] {
        let task = shared.open_task(project);
        shared
            .desk
            .act(|w, window, cx| w.open_tag_picker(window, cx));
        shared.tag_elsewhere(project, &task, "agent");

        shared.desk.cx.simulate_input("mine");
        shared.desk.keys("enter cmd-enter");
        shared.sync();

        assert_eq!(
            shared.tags(project, &task),
            ["agent", "keep", "mine", "old"],
            "{project}"
        );
    }
}

#[gpui::test]
fn a_tag_added_between_reading_and_writing_the_task_is_kept(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    for project in [WORK, BASE] {
        let task = shared.open_task(project);
        let (service, id) = writer(&shared.machines, project);
        let (id, uid) = (id.to_string(), task.uid.clone());
        shared
            .machines
            .before_next_change(move || add_tag(&service, &id, &uid, "agent"));

        shared.desk.act(|w, _, cx| w.remove_detail_tag("old", cx));
        shared.sync();

        assert_eq!(shared.tags(project, &task), ["agent", "keep"], "{project}");
    }
}

#[gpui::test]
fn two_tags_removed_in_a_row_both_go(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    let task = shared.open_task(SHELF);
    shared.desk.act(|w, _, cx| {
        w.remove_detail_tag("old", cx);
        w.remove_detail_tag("keep", cx);
    });
    shared.settle();
    assert_eq!(shared.tags(SHELF, &task), [""; 0]);
}

#[gpui::test]
fn a_priority_set_just_before_the_window_closes_is_kept(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    let task = shared.open_task(OWN);
    shared.desk.act(|w, window, cx| {
        let command = WindowCommand::SetTaskPriority {
            task: task.clone(),
            seen: vec![Priority::Normal],
            priority: Priority::High,
        };
        w.dispatch_window_command(command, Some(window), cx);
        window.remove_window();
    });

    cx.quit();

    assert_eq!(shared.stored(OWN, &task).priority, Priority::High);
}

#[gpui::test]
fn a_priority_replaces_what_another_program_set_on_a_fully_editable_project(
    cx: &mut TestAppContext,
) {
    let mut shared = Shared::open(cx);
    let task = shared.open_task(SHELF);
    let (service, id) = writer(&shared.machines, SHELF);
    let theirs = TaskChanges {
        priority: Some(Priority::High),
        ..Default::default()
    };
    service
        .change_task(id, &task.uid, theirs, &Default::default(), today())
        .unwrap();
    shared.desk.act(|w, _, cx| {
        w.request_priority_change(task.clone(), vec![Priority::Normal], Priority::Low, cx);
    });
    shared.settle();
    assert_eq!(shared.stored(SHELF, &task).priority, Priority::Low);
}

#[gpui::test]
fn the_body_another_program_wrote_during_a_save_is_shown(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    let task = shared.open_task(OWN);
    shared.change_body_after_a_write_of("typed title");

    shared.desk.type_title("typed title");
    shared
        .desk
        .act(|w, window, cx| w.commit_detail_title(window, cx));
    shared.settle();

    assert_eq!(
        shared.stored(OWN, &task).body.trim(),
        "first line, extended"
    );
    assert_eq!(shared.typed_body().trim(), "first line, extended");
}

#[gpui::test]
fn a_body_typed_while_another_program_wrote_one_does_not_replace_it(cx: &mut TestAppContext) {
    type Change = fn(&mut Shared, &TaskRef);
    let changes: [(&str, Change); 4] = [
        ("typed title", |shared, _| {
            shared.desk.type_title("typed title");
            shared
                .desk
                .act(|w, window, cx| w.commit_detail_title(window, cx));
        }),
        ("priority: high", |shared, task| {
            let command = WindowCommand::SetTaskPriority {
                task: task.clone(),
                seen: vec![Priority::Normal],
                priority: Priority::High,
            };
            shared
                .desk
                .act(|w, window, cx| w.dispatch_window_command(command, Some(window), cx));
        }),
        ("state: doing", |shared, task| {
            shared
                .desk
                .act(|w, _, cx| w.request_move_task(task.clone(), "doing".into(), cx));
        }),
        ("mine", |shared, _| {
            shared
                .desk
                .act(|w, window, cx| w.open_tag_picker(window, cx));
            shared.desk.cx.simulate_input("mine");
            shared.desk.keys("enter cmd-enter");
        }),
    ];
    for (marker, change) in changes {
        let mut shared = Shared::open(cx);
        let task = shared.open_task(OWN);
        shared.type_body("typed body");
        shared.change_body_after_a_write_of(marker);

        change(&mut shared, &task);
        shared.settle();
        assert_eq!(
            shared.stored(OWN, &task).body.trim(),
            "first line, extended",
            "{marker}"
        );
        assert!(shared.is_in_conflict(), "{marker}");
        assert_eq!(shared.typed_body(), "typed body", "{marker}");

        shared.save_body();
        assert_eq!(
            shared.stored(OWN, &task).body.trim(),
            "first line, extended",
            "{marker}"
        );
    }
}

#[gpui::test]
fn what_someone_else_wrote_shows_after_an_own_change_was_refused(cx: &mut TestAppContext) {
    let mut shared = Shared::open(cx);
    let task = shared.open_task(OWN);
    shared.settle();
    shared.type_body("typed");
    shared.tag_elsewhere(OWN, &task, "theirs");

    let (page, moved) = (task.clone(), task.clone());
    shared.desk.act(move |w, window, cx| {
        w.push_detail(page, window, cx);
        w.request_move_task(moved, "no such state".into(), cx);
    });
    shared.settle();

    assert!(shared.is_in_conflict());
    assert_eq!(shared.typed_body(), "typed");
}
