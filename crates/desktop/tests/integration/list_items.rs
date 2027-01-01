use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use cadet_app::TaskChanges;
use cadet_core::FieldValue;
use cadet_desktop::list_items::{ListChange, ListItems, ListPart};
use cadet_desktop::prefs::DesktopPrefs;
use cadet_desktop::service::{CadetService, CreateDraft, TaskRef};
use cadet_desktop::state::{NavTarget, SmartView};
use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext, px, size};
use serde_json::Value;

use crate::support::Machines;
use crate::support::desk::{Desk, WORK, draft, form, today};

const FIELD: &str = "review_ready";

fn declare_field(config: &Path) {
    let text = std::fs::read_to_string(config).unwrap();
    std::fs::write(
        config,
        format!(
            "{text}\n[[fields]]\nname = \"{FIELD}\"\ntype = \"enum\"\nvalues = [\"yes\", \"no\"]\n"
        ),
    )
    .unwrap();
}

fn with_value(title: &str, value: &str) -> CreateDraft {
    CreateDraft {
        title: title.into(),
        fields: BTreeMap::from([(FIELD.into(), FieldValue::Str(value.into()))]),
        ..CreateDraft::default()
    }
}

fn show_field(desk: &mut Desk) {
    desk.act(|view, _, cx| {
        view.change_list_items(
            ListChange::Field {
                name: FIELD.into(),
                shown: true,
            },
            cx,
        )
    });
}

fn draw(cx: &mut VisualTestContext) {
    cx.update(|window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    });
    cx.run_until_parked();
}

fn node(cx: &mut VisualTestContext, id: &str) -> Option<Value> {
    cx.simulate_accessibility_activation();
    draw(cx);
    let raw = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    let tree: Value = serde_json::from_str(&raw).unwrap();
    let wanted = format!("Name(\"{id}\")");
    tree["nodes"]
        .as_object()?
        .values()
        .find(|node| node["element_id"] == wanted.as_str())
        .cloned()
}

fn row_label(desk: &mut Desk, task: &TaskRef) -> String {
    let id = format!("task-row-{}-{}", task.project_id, task.uid);
    node(&mut desk.cx, &id).expect(&id)["aria"]["label"]
        .as_str()
        .unwrap()
        .to_string()
}

fn focused(cx: &mut VisualTestContext, id: &str) -> bool {
    draw(cx);
    let raw = cx
        .update(|window, _| window.debug_a11y_tree_json())
        .unwrap();
    let tree: Value = serde_json::from_str(&raw).unwrap();
    let wanted = format!("Name(\"{id}\")");
    tree["gpui_focus"]
        .as_str()
        .is_some_and(|key| tree["nodes"][key]["element_id"] == wanted.as_str())
}

fn press(cx: &mut VisualTestContext, key: &'static str) {
    let keystroke = Keystroke::parse(key).unwrap();
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
    draw(cx);
}

fn tab_to(cx: &mut VisualTestContext, id: &str) {
    for _ in 0..80 {
        if focused(cx, id) {
            return;
        }
        press(cx, "tab");
    }
    panic!("tab never reached {id}");
}

fn open_list_settings(desk: &mut Desk, cx: &mut TestAppContext) -> VisualTestContext {
    desk.act(|view, _, cx| view.open_preferences(cx));
    let handle = desk
        .read(|view| view.settings_controller().slot().handle())
        .unwrap();
    let mut settings = VisualTestContext::from_window(handle, cx);
    settings.simulate_accessibility_activation();
    tab_to(&mut settings, "List");
    press(&mut settings, "space");
    settings
}

#[gpui::test]
fn a_chosen_field_shows_and_follows_edits_in_served_and_local_projects(cx: &mut TestAppContext) {
    let machines = Machines::new();
    declare_field(&machines.root().join("work/project.toml"));
    declare_field(&machines.root().join("own/project.toml"));
    let studio = CadetService::new(machines.studio());
    studio
        .create_task("work", with_value("Served", "yes"), today())
        .unwrap();
    studio
        .create_task(
            "base",
            CreateDraft {
                title: "Without the field".into(),
                ..CreateDraft::default()
            },
            today(),
        )
        .unwrap();
    let mac = CadetService::new(machines.mac());
    mac.save_source(form(&machines), &|_| {}).unwrap();
    mac.create_task("own", with_value("Local", "no"), today())
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    desk.act(|view, window, cx| view.select_nav(NavTarget::Smart(SmartView::All), window, cx));
    show_field(&mut desk);

    let served = desk.wait_task(WORK, "Served");
    let local = desk.wait_task("own", "Local");
    let without = desk.wait_task("studio/base", "Without the field");
    assert_eq!(
        row_label(&mut desk, &served),
        "WRK-1, Served, todo, Normal priority, review_ready: yes"
    );
    assert_eq!(
        row_label(&mut desk, &local),
        "OWN-1, Local, todo, Normal priority, review_ready: no"
    );
    assert_eq!(
        row_label(&mut desk, &without),
        "BAS-1, Without the field, todo, Normal priority"
    );

    machines.edit_work_file("review_ready: \"yes\"", "review_ready: \"no\"");
    desk.act(|_, window, _| window.activate_window());
    desk.pass(Duration::from_secs(62));
    desk.wait("the served edit", |view| {
        view.model().project_snapshot(WORK).is_some_and(|project| {
            project.tasks[0].summary.fields.get(FIELD) == Some(&FieldValue::Str("no".into()))
        })
    });
    assert_eq!(
        row_label(&mut desk, &served),
        "WRK-1, Served, todo, Normal priority, review_ready: no"
    );

    let detail = mac.load_task_detail("own", &local.uid).unwrap();
    let changes = TaskChanges {
        fields: BTreeMap::from([(FIELD.into(), Some(FieldValue::Str("yes".into())))]),
        ..TaskChanges::default()
    };
    mac.update_task("own", &local.uid, &detail.revision, changes, today())
        .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("the local edit", |view| {
        view.model().project_snapshot("own").is_some_and(|project| {
            project.tasks[0].summary.fields.get(FIELD) == Some(&FieldValue::Str("yes".into()))
        })
    });
    assert_eq!(
        row_label(&mut desk, &local),
        "OWN-1, Local, todo, Normal priority, review_ready: yes"
    );
}

#[gpui::test]
fn the_list_section_of_preferences_works_from_the_keyboard(cx: &mut TestAppContext) {
    let machines = Machines::new();
    declare_field(&machines.root().join("own/project.toml"));
    CadetService::new(machines.mac())
        .create_task("own", with_value("Local", "yes"), today())
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task("own", "Local");
    desk.wait("the project's config", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.config.is_some())
    });
    let mut settings = open_list_settings(&mut desk, cx);
    tab_to(&mut settings, "list-part-key");
    press(&mut settings, "space");
    tab_to(&mut settings, "list-field-review_ready");
    let before = node(&mut settings, "list-field-review_ready").unwrap();
    assert_eq!(before["aria"]["role"], "CheckBox");
    assert_eq!(before["aria"]["label"], "review_ready, own");
    assert_eq!(before["aria"]["toggled"], "False");
    press(&mut settings, "space");
    settings.run_until_parked();
    let after = node(&mut settings, "list-field-review_ready").unwrap();
    assert_eq!(after["aria"]["toggled"], "True");
    assert_eq!(
        row_label(&mut desk, &task),
        "Local, todo, Normal priority, review_ready: yes"
    );

    desk.wait("the choice to be saved", |_| {
        let (saved, _) = DesktopPrefs::load_from(&machines.mac());
        saved.list.shows_field(FIELD) && !saved.list.shows(ListPart::Key)
    });

    tab_to(&mut settings, "list-settings-reset");
    press(&mut settings, "space");
    assert_eq!(
        row_label(&mut desk, &task),
        "OWN-1, Local, todo, Normal priority"
    );
    desk.wait("the defaults to be saved", |_| {
        DesktopPrefs::load_from(&machines.mac()).0.list == ListItems::default()
    });
}

#[gpui::test]
fn a_field_no_project_declares_can_be_chosen_again(cx: &mut TestAppContext) {
    let machines = Machines::new();
    std::fs::write(
        DesktopPrefs::path(&machines.mac()),
        "list_fields = [\"gone\"]\n",
    )
    .unwrap();
    let mut desk = Desk::open(&machines, cx);
    let mut settings = open_list_settings(&mut desk, cx);

    tab_to(&mut settings, "list-field-gone");
    press(&mut settings, "space");
    assert!(desk.read(|view| view.prefs().list.fields.is_empty()));
    assert!(focused(&mut settings, "list-field-gone"));
    press(&mut settings, "space");
    assert_eq!(desk.read(|view| view.prefs().list.fields.clone()), ["gone"]);
}

#[gpui::test]
fn tabbing_through_many_fields_scrolls_to_the_focused_one(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    let mut text = std::fs::read_to_string(&config).unwrap();
    for number in 10..50 {
        text.push_str(&format!(
            "\n[[fields]]\nname = \"field_{number}\"\ntype = \"str\"\n"
        ));
    }
    std::fs::write(&config, text).unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.wait("the project's config", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.config.is_some())
    });
    let mut settings = open_list_settings(&mut desk, cx);

    tab_to(&mut settings, "list-field-field_49");
    draw(&mut settings);
    let bounds = settings.debug_bounds("list-choice-field_49").unwrap();
    let height = settings.update(|window, _| window.viewport_size().height);
    assert!(
        bounds.top() >= px(0.) && bounds.bottom() <= height,
        "{bounds:?}"
    );
}

#[gpui::test]
fn hidden_parts_leave_the_row_and_its_accessible_name(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let mac = CadetService::new(machines.mac());
    let titled = |title: &str| CreateDraft {
        title: title.into(),
        ..CreateDraft::default()
    };
    let parent = mac
        .create_task(
            "own",
            CreateDraft {
                due: Some("2099-01-02".into()),
                tags: vec!["maps".into()],
                ..titled("Local")
            },
            today(),
        )
        .unwrap()
        .created;
    mac.create_task(
        "own",
        CreateDraft {
            parent: cadet_core::TaskUid::parse(&parent.uid),
            ..titled("Part")
        },
        today(),
    )
    .unwrap();
    mac.create_task("own", titled("First"), today()).unwrap();
    mac.add_dependency("own", &parent.uid, "OWN-3", today())
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task("own", "Local");
    desk.wait("the sub-task count", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.tasks.iter().any(|row| row.progress.is_some()))
    });
    assert_eq!(
        row_label(&mut desk, &task),
        "OWN-1, Local, todo, waiting on 1 prerequisite, 0 of 1 sub-tasks done, due 2099-01-02, Normal priority, tags maps"
    );
    let uid = &task.uid;
    let row: &'static str = format!("task-row-own-{uid}").leak();
    let title: &'static str = format!("task-title-{uid}").leak();
    let details: &'static str = format!("task-details-{uid}").leak();
    let count: &'static str = format!("sub-task-count-{uid}").leak();
    assert!(desk.cx.debug_bounds(details).unwrap().size.width > px(150.));
    assert!(desk.cx.debug_bounds(count).is_some());

    for part in ListPart::ALL {
        desk.act(move |view, _, cx| {
            view.change_list_items(ListChange::Part { part, shown: false }, cx)
        });
    }
    assert_eq!(row_label(&mut desk, &task), "Local, todo");
    let status = format!("task-status-{}-{uid}", task.project_id);
    assert_eq!(
        node(&mut desk.cx, &status).unwrap()["aria"]["label"],
        "Mark Local done, currently todo"
    );
    assert_eq!(desk.cx.debug_bounds(details).unwrap().size.width, px(0.));
    assert_eq!(
        desk.cx.debug_bounds(title).unwrap().left(),
        desk.cx.debug_bounds(row).unwrap().left() + px(4.)
    );
    assert!(desk.cx.debug_bounds(count).is_none());
}

#[gpui::test]
fn long_fields_leave_room_for_the_title_and_stay_inside_the_row(cx: &mut TestAppContext) {
    const LONG: &str = "status_of_the_customer_acceptance";
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!("{text}\n[[fields]]\nname = \"{LONG}\"\ntype = \"str\"\n"),
    )
    .unwrap();
    CadetService::new(machines.mac())
        .create_task(
            "own",
            CreateDraft {
                title: "Check the trail conditions before the whole group sets out".into(),
                tags: vec!["maps".into(), "safety".into()],
                fields: BTreeMap::from([(
                    LONG.into(),
                    FieldValue::Str("waiting for the signed form from the office".into()),
                )]),
                ..CreateDraft::default()
            },
            today(),
        )
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    let task = desk.wait_task(
        "own",
        "Check the trail conditions before the whole group sets out",
    );
    desk.act(|view, _, cx| {
        view.change_list_items(
            ListChange::Field {
                name: LONG.into(),
                shown: true,
            },
            cx,
        )
    });
    let row: &'static str = format!("task-row-own-{}", task.uid).leak();
    let title: &'static str = format!("task-title-{}", task.uid).leak();
    let chip: &'static str = format!("task-field-{}-{LONG}", task.uid).leak();
    let sidebar = desk.read(|view| f32::from(view.sidebar_width()));

    // The narrowest list that still has the field beside the title.
    desk.cx.simulate_resize(size(px(sidebar + 786.), px(720.)));
    draw(&mut desk.cx);
    let beside = desk.cx.debug_bounds(chip).unwrap();
    let wide_row = desk.cx.debug_bounds(row).unwrap();
    assert!(beside.top() < wide_row.top() + px(28.));
    assert!(beside.right() <= wide_row.right());
    assert!(desk.cx.debug_bounds(title).unwrap().size.width >= px(200.));

    desk.cx.simulate_resize(size(px(560.), px(480.)));
    draw(&mut desk.cx);
    let below = desk.cx.debug_bounds(chip).unwrap();
    let narrow_row = desk.cx.debug_bounds(row).unwrap();
    assert!(below.top() >= narrow_row.top() + px(28.));
    assert!(below.bottom() <= narrow_row.bottom());
    assert!(below.right() <= narrow_row.right());
    assert!(narrow_row.right() <= px(560.));
}

#[gpui::test]
fn a_choice_whose_save_failed_is_written_by_the_next_save(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let file = DesktopPrefs::path(&machines.mac());
    let mut desk = Desk::open(&machines, cx);
    std::fs::create_dir(&file).unwrap();
    show_field(&mut desk);
    let mut settings = open_list_settings(&mut desk, cx);
    let deadline = Instant::now() + Duration::from_secs(10);
    let notice = loop {
        if let Some(notice) = node(&mut settings, "list-settings-notice") {
            break notice;
        }
        assert!(Instant::now() < deadline, "no notice about the failed save");
        std::thread::sleep(Duration::from_millis(5));
    };
    let text = notice["aria"]["value"].as_str().unwrap();
    assert!(
        text.contains("failed to save desktop preferences"),
        "{text}"
    );

    std::fs::remove_dir(&file).unwrap();
    desk.act(|view, _, cx| view.toggle_sidebar(cx));
    desk.wait("the choice to be saved", |_| {
        DesktopPrefs::load_from(&machines.mac())
            .0
            .list
            .shows_field(FIELD)
    });
}

#[gpui::test]
fn a_task_without_a_number_keeps_its_mark_when_keys_are_hidden(cx: &mut TestAppContext) {
    let mut machines = Machines::new();
    let mut desk = Desk::with_source(&machines, cx);
    desk.wait("background saving", |view| {
        view.model()
            .project_snapshot(WORK)
            .and_then(|project| project.remote.as_ref())
            .is_some_and(|remote| remote.queue.enabled())
    });
    machines.stop();
    desk.act(|view, window, cx| {
        view.select_nav(NavTarget::Project(WORK.into()), window, cx);
        view.change_list_items(
            ListChange::Part {
                part: ListPart::Key,
                shown: false,
            },
            cx,
        );
        view.request_create_task(WORK.into(), draft("Pack lunch"), cx);
    });
    let task = desk.wait_task(WORK, "Pack lunch");
    assert_eq!(task.key.number, 0);
    let label = row_label(&mut desk, &task);
    assert!(
        label.starts_with("Waiting for a task number, Pack lunch, todo"),
        "{label}"
    );
}

fn declare_named_field(config: &Path, name: &str) {
    let text = std::fs::read_to_string(config).unwrap();
    std::fs::write(
        config,
        format!("{text}\n[[fields]]\nname = \"{name}\"\ntype = \"str\"\n"),
    )
    .unwrap();
}

#[gpui::test]
fn unavailable_saved_choice_keeps_declared_field_beside_title_in_mixed_list(
    cx: &mut TestAppContext,
) {
    const LATER: &str = "later_field";
    let machines = Machines::new();
    declare_field(&machines.root().join("own/project.toml"));
    let mac = CadetService::new(machines.mac());
    let with_field = mac
        .create_task("own", with_value("With field", "yes"), today())
        .unwrap()
        .created;
    let without_field = mac
        .create_task("own", draft("Without field"), today())
        .unwrap()
        .created;

    let mut desk = Desk::open(&machines, cx);
    desk.wait("the project's config", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.config.is_some() && project.tasks.len() == 2)
    });
    let sidebar = desk.read(|view| f32::from(view.sidebar_width()));
    desk.cx.simulate_resize(size(px(sidebar + 786.), px(720.)));

    let row_with: &'static str = format!("task-row-own-{}", with_field.uid).leak();
    let row_without: &'static str = format!("task-row-own-{}", without_field.uid).leak();
    let chip: &'static str = format!("task-field-{}-{FIELD}", with_field.uid).leak();

    show_field(&mut desk);
    draw(&mut desk.cx);
    let baseline_row = desk.cx.debug_bounds(row_with).unwrap();
    let baseline_other = desk.cx.debug_bounds(row_without).unwrap();
    let baseline_chip = desk.cx.debug_bounds(chip).unwrap();
    assert_eq!(baseline_row.size.height, baseline_other.size.height);
    assert!(baseline_chip.top() < baseline_row.top() + px(28.));

    desk.act(|view, _, cx| {
        view.change_list_items(
            ListChange::Field {
                name: LATER.into(),
                shown: true,
            },
            cx,
        )
    });
    draw(&mut desk.cx);
    assert_eq!(
        desk.read(|view| view.prefs().list.fields.clone()),
        [FIELD, LATER]
    );
    assert_eq!(desk.cx.debug_bounds(row_with).unwrap(), baseline_row);
    assert_eq!(desk.cx.debug_bounds(row_without).unwrap(), baseline_other);
    assert_eq!(desk.cx.debug_bounds(chip).unwrap(), baseline_chip);

    desk.cx.simulate_resize(size(px(560.), px(480.)));
    draw(&mut desk.cx);
    let narrow_row = desk.cx.debug_bounds(row_with).unwrap();
    let narrow_chip = desk.cx.debug_bounds(chip).unwrap();
    assert!(narrow_chip.top() >= narrow_row.top() + px(28.));
    assert!(narrow_chip.bottom() <= narrow_row.bottom());
    assert!(narrow_chip.right() <= narrow_row.right());
    assert!(narrow_row.right() <= px(560.));
}

#[gpui::test]
fn server_reload_and_offline_cache_keep_saved_choices_and_update_layout(cx: &mut TestAppContext) {
    const LATER: &str = "later_field";
    let mut machines = Machines::new();
    declare_field(&machines.root().join("own/project.toml"));
    let mac = CadetService::new(machines.mac());
    let local = mac
        .create_task("own", with_value("Local item", "yes"), today())
        .unwrap()
        .created;
    mac.save_source(form(&machines), &|_| {}).unwrap();
    let studio = CadetService::new(machines.studio());
    studio
        .create_task("work", draft("Served task"), today())
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    desk.wait("both projects loaded", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|p| p.config.is_some())
            && view
                .model()
                .project_snapshot(WORK)
                .is_some_and(|p| p.config.is_some() && !p.tasks.is_empty())
    });
    desk.act(|view, window, cx| {
        view.select_nav(NavTarget::Smart(SmartView::All), window, cx);
        view.change_list_items(
            ListChange::Field {
                name: FIELD.into(),
                shown: true,
            },
            cx,
        );
        view.change_list_items(
            ListChange::Field {
                name: LATER.into(),
                shown: true,
            },
            cx,
        );
    });
    let sidebar = desk.read(|view| f32::from(view.sidebar_width()));
    desk.cx.simulate_resize(size(px(sidebar + 786.), px(720.)));
    draw(&mut desk.cx);
    let local_row: &'static str = format!("task-row-own-{}", local.uid).leak();
    let local_chip: &'static str = format!("task-field-{}-{FIELD}", local.uid).leak();
    let before_row = desk.cx.debug_bounds(local_row).unwrap();
    assert!(desk.cx.debug_bounds(local_chip).unwrap().top() < before_row.top() + px(28.));

    declare_named_field(&machines.root().join("work/project.toml"), LATER);
    let served = studio
        .create_task(
            "work",
            CreateDraft {
                title: "Served with field".into(),
                fields: BTreeMap::from([(LATER.into(), FieldValue::Str("ready".into()))]),
                ..CreateDraft::default()
            },
            today(),
        )
        .unwrap()
        .created;
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("served field declaration loaded", |view| {
        view.model().project_snapshot(WORK).is_some_and(|p| {
            p.config
                .as_ref()
                .is_some_and(|c| c.fields.iter().any(|f| f.name == LATER))
                && p.tasks.len() == 2
        })
    });
    draw(&mut desk.cx);
    assert_eq!(
        desk.read(|view| view.prefs().list.fields.clone()),
        [FIELD, LATER]
    );
    let served_row: &'static str = format!("task-row-{WORK}-{}", served.uid).leak();
    let served_chip: &'static str = format!("task-field-{}-{LATER}", served.uid).leak();
    let after_local_row = desk.cx.debug_bounds(local_row).unwrap();
    let after_served_row = desk.cx.debug_bounds(served_row).unwrap();
    assert!(desk.cx.debug_bounds(local_chip).unwrap().top() >= after_local_row.top() + px(28.));
    assert!(desk.cx.debug_bounds(served_chip).unwrap().top() >= after_served_row.top() + px(28.));

    desk.act(|view, _, cx| {
        view.change_list_items(
            ListChange::Field {
                name: "gone".into(),
                shown: true,
            },
            cx,
        );
    });
    desk.wait("saved choices written", |_| {
        DesktopPrefs::load_from(&machines.mac()).0.list.fields == [FIELD, LATER, "gone"]
    });
    machines.stop();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("cached reload finished", |view| {
        view.active_requests() == 0
            && view.model().remote_problem(WORK).is_some()
            && view
                .model()
                .project_snapshot(WORK)
                .is_some_and(|p| p.config.is_some() && p.tasks.len() == 2)
    });
    assert_eq!(
        desk.read(|view| view.prefs().list.fields.clone()),
        [FIELD, LATER, "gone"]
    );
    desk.cx.simulate_resize(size(px(sidebar + 1012.), px(720.)));
    draw(&mut desk.cx);
    let wide_local_row = desk.cx.debug_bounds(local_row).unwrap();
    let wide_served_row = desk.cx.debug_bounds(served_row).unwrap();
    assert!(desk.cx.debug_bounds(local_chip).unwrap().top() < wide_local_row.top() + px(28.));
    assert!(desk.cx.debug_bounds(served_chip).unwrap().top() < wide_served_row.top() + px(28.));
    desk.cx.simulate_resize(size(px(sidebar + 786.), px(720.)));
    draw(&mut desk.cx);
    let mid_local_row = desk.cx.debug_bounds(local_row).unwrap();
    let mid_served_row = desk.cx.debug_bounds(served_row).unwrap();
    assert!(desk.cx.debug_bounds(local_chip).unwrap().top() >= mid_local_row.top() + px(28.));
    assert!(desk.cx.debug_bounds(served_chip).unwrap().top() >= mid_served_row.top() + px(28.));
}
