use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use cadet_core::FieldValue;
use cadet_desktop::list_items::{FieldChoice, field_choices};
use cadet_desktop::service::{CadetService, CreateDraft};
use cadet_desktop::state::{NavTarget, SmartView};
use gpui::TestAppContext;

use crate::support::Machines;
use crate::support::a11y::{node, open_list_settings, press, row_label, tab_to};
use crate::support::desk::{Desk, WORK, draft, form, today};

fn declare_field(config: &Path, name: &str, label: Option<&str>) {
    let text = std::fs::read_to_string(config).unwrap();
    let mut extra =
        format!("\n[[fields]]\nname = \"{name}\"\ntype = \"enum\"\nvalues = [\"yes\", \"no\"]\n");
    if let Some(label) = label {
        extra.push_str(&format!("label = \"{label}\"\n"));
    }
    std::fs::write(config, format!("{text}{extra}")).unwrap();
}

fn with_value(title: &str, field: &str, value: &str) -> CreateDraft {
    CreateDraft {
        title: title.into(),
        fields: BTreeMap::from([(field.into(), FieldValue::Str(value.into()))]),
        ..CreateDraft::default()
    }
}

fn show_field(desk: &mut Desk, field: &str) {
    desk.act(|view, _, cx| {
        view.change_list_items(
            cadet_desktop::list_items::ListChange::Field {
                name: field.into(),
                shown: true,
            },
            cx,
        )
    });
}

#[gpui::test]
fn each_task_row_uses_its_own_projects_label_even_in_combined_lists(cx: &mut TestAppContext) {
    let machines = Machines::new();
    declare_field(
        &machines.root().join("work/project.toml"),
        "review_status",
        Some("Review status"),
    );
    declare_field(
        &machines.root().join("own/project.toml"),
        "review_status",
        Some("Check status"),
    );
    let studio = CadetService::new(machines.studio());
    studio
        .create_task(
            "work",
            with_value("Served", "review_status", "yes"),
            today(),
        )
        .unwrap();
    let mac = CadetService::new(machines.mac());
    mac.save_source(form(&machines), &|_| {}).unwrap();
    mac.create_task("own", with_value("Local", "review_status", "no"), today())
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait_synced();
    desk.act(|view, window, cx| view.select_nav(NavTarget::Smart(SmartView::All), window, cx));
    show_field(&mut desk, "review_status");

    let served = desk.wait_task(WORK, "Served");
    let local = desk.wait_task("own", "Local");
    assert_eq!(
        row_label(&mut desk, &served),
        "WRK-1, Served, todo, Normal priority, Review status: yes"
    );
    assert_eq!(
        row_label(&mut desk, &local),
        "OWN-1, Local, todo, Normal priority, Check status: no"
    );
}

#[gpui::test]
fn a_label_only_update_shows_after_a_refresh(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    declare_field(&config, "review_status", Some("Review status"));
    let mac = CadetService::new(machines.mac());
    mac.create_task("own", with_value("Local", "review_status", "yes"), today())
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    show_field(&mut desk, "review_status");
    let local = desk.wait_task("own", "Local");
    assert_eq!(
        row_label(&mut desk, &local),
        "OWN-1, Local, todo, Normal priority, Review status: yes"
    );

    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        text.replace("label = \"Review status\"", "label = \"Approval state\""),
    )
    .unwrap();
    desk.act(|view, _, cx| view.request_refresh_workspace(cx));
    desk.wait("the new label", |view| {
        view.model().project_snapshot("own").is_some_and(|project| {
            project
                .config
                .as_ref()
                .is_some_and(|cfg| cfg.fields[0].label.as_deref() == Some("Approval state"))
        })
    });
    assert_eq!(
        row_label(&mut desk, &local),
        "OWN-1, Local, todo, Normal priority, Approval state: yes"
    );
}

#[gpui::test]
fn preferences_disambiguates_colliding_labels_and_toggles_only_the_chosen_one(
    cx: &mut TestAppContext,
) {
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    declare_field(&config, "review_status", Some("Review status"));
    declare_field(&config, "risk_high", Some("Risk"));
    declare_field(&config, "risk_low", Some("Risk"));
    let mac = CadetService::new(machines.mac());
    mac.create_task("own", with_value("Local", "review_status", "yes"), today())
        .unwrap();

    let mut desk = Desk::open(&machines, cx);
    desk.wait("the project's config", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.config.is_some())
    });
    let mut settings = open_list_settings(&mut desk, cx);

    let review = node(&mut settings, "list-field-review_status").unwrap();
    assert_eq!(review["aria"]["role"], "CheckBox");
    assert_eq!(review["aria"]["label"], "Review status, own");
    assert_eq!(review["aria"]["toggled"], "False");

    for (field, expected) in [
        ("risk_high", "Risk (risk_high), own"),
        ("risk_low", "Risk (risk_low), own"),
    ] {
        let choice = node(&mut settings, &format!("list-field-{field}")).unwrap();
        assert_eq!(choice["aria"]["label"], expected);
        assert_eq!(choice["aria"]["toggled"], "False");
    }

    tab_to(&mut settings, "list-field-risk_high");
    press(&mut settings, "space");
    settings.run_until_parked();
    let toggled = node(&mut settings, "list-field-risk_high").unwrap();
    assert_eq!(toggled["aria"]["toggled"], "True");
    let untouched = node(&mut settings, "list-field-risk_low").unwrap();
    assert_eq!(
        untouched["aria"]["toggled"], "False",
        "toggling one colliding field must not enable the other"
    );
    desk.wait("the choice to be saved", |_| {
        let (saved, _) = cadet_desktop::prefs::DesktopPrefs::load_from(&machines.mac());
        saved.list.shows_field("risk_high") && !saved.list.shows_field("risk_low")
    });

    tab_to(&mut settings, "list-field-review_status");
    press(&mut settings, "space");
    settings.run_until_parked();
    let after = node(&mut settings, "list-field-review_status").unwrap();
    assert_eq!(after["aria"]["toggled"], "True");
    desk.wait("the second choice to be saved", |_| {
        let (saved, _) = cadet_desktop::prefs::DesktopPrefs::load_from(&machines.mac());
        saved.list.shows_field("review_status")
    });
}

#[gpui::test]
fn two_fields_sharing_a_label_stay_distinguishable_in_the_editors(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.root().join("own/project.toml");
    declare_field(&config, "risk_high", Some("Risk"));
    declare_field(&config, "risk_low", Some("Risk"));
    let mut values = BTreeMap::new();
    values.insert("risk_high".to_string(), FieldValue::Str("yes".into()));
    values.insert("risk_low".to_string(), FieldValue::Str("no".into()));
    let mac = CadetService::new(machines.mac());
    mac.create_task(
        "own",
        CreateDraft {
            title: "Local".into(),
            fields: values,
            ..CreateDraft::default()
        },
        today(),
    )
    .unwrap();

    let mut desk = Desk::open(&machines, cx);
    let local = desk.wait_task("own", "Local");
    desk.act(|view, window, cx| {
        view.push_detail(local.clone(), window, cx);
    });
    desk.wait("the detail editor", |view| view.detail_editor().is_some());
    for (field, expected) in [("risk_high", "risk_high"), ("risk_low", "risk_low")] {
        let clear = node(&mut desk.cx, &format!("detail-field-clear-{field}"))
            .unwrap_or_else(|| panic!("clear control for {field}"));
        let label = clear["aria"]["label"].as_str().unwrap().to_string();
        assert!(
            label.contains(&format!("Risk ({expected})")),
            "{field}: {label}"
        );
    }
    let first = node(&mut desk.cx, "detail-field-clear-risk_high").unwrap();
    let second = node(&mut desk.cx, "detail-field-clear-risk_low").unwrap();
    assert_ne!(
        first["aria"]["label"], second["aria"]["label"],
        "the two editors must name their field"
    );
    desk.keys("escape");

    let work = machines.root().join("work/project.toml");
    let text = std::fs::read_to_string(&work).unwrap();
    std::fs::write(
        &work,
        format!(
            "{text}\n[[fields]]\nname = \"risk_a\"\ntype = \"enum\"\nvalues = [\"yes\", \"no\"]\nrequired = true\ndefault = \"yes\"\nlabel = \"Risk\"\n\n[[fields]]\nname = \"risk_b\"\ntype = \"enum\"\nvalues = [\"yes\", \"no\"]\nrequired = true\ndefault = \"yes\"\nlabel = \"Risk\"\n"
        ),
    )
    .unwrap();
    let studio = CadetService::new(machines.studio());
    studio
        .create_task("work", draft("Served"), today())
        .unwrap();
    let mut desk = Desk::with_source(&machines, cx);
    desk.wait_synced();
    desk.act(|w, window, cx| {
        w.open_quick_create(window, cx);
        w.quick_create_view()
            .unwrap()
            .update(cx, |form, cx| form.select_project_by_id(WORK, window, cx));
    });
    desk.cx.simulate_input("Pack a lunch");
    for (idx, field, expected) in [
        (0, "risk_a", "Risk (risk_a)"),
        (1, "risk_b", "Risk (risk_b)"),
    ] {
        let picker = node(&mut desk.cx, &format!("create-req-enum-{idx}-{field}"))
            .unwrap_or_else(|| panic!("quick create field {field}"));
        let label = picker["aria"]["label"].as_str().unwrap().to_string();
        assert!(
            label.starts_with(&format!("{expected}, required")),
            "{label}"
        );
    }
}

#[gpui::test]
fn quick_create_and_detail_present_a_labelled_required_enum(cx: &mut TestAppContext) {
    let machines = Machines::new();
    let config = machines.root().join("work/project.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{text}\n[[fields]]\nname = \"review_status\"\ntype = \"enum\"\nvalues = [\"yes\", \"no\"]\nrequired = true\ndefault = \"yes\"\nlabel = \"Review status with a deliberately long winding wording\"\n"
        ),
    )
    .unwrap();
    let studio = CadetService::new(machines.studio());
    studio
        .create_task("work", draft("Served"), today())
        .unwrap();

    let mut desk = Desk::with_source(&machines, cx);
    desk.wait_synced();
    desk.act(|w, window, cx| {
        w.open_quick_create(window, cx);
        w.quick_create_view()
            .unwrap()
            .update(cx, |form, cx| form.select_project_by_id(WORK, window, cx));
    });
    desk.cx.simulate_input("Pack a lunch");
    let picker = node(&mut desk.cx, "create-req-enum-0-review_status")
        .expect("required enum field in quick create");
    assert!(
        picker["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Review status with a deliberately long winding wording, required"),
        "{picker}"
    );
    desk.keys("cmd-enter");

    let served = desk.wait_task(WORK, "Pack a lunch");
    desk.act(|view, window, cx| {
        view.push_detail(served.clone(), window, cx);
    });
    desk.wait("the detail editor", |view| view.detail_editor().is_some());
    let enum_button = node(&mut desk.cx, "detail-field-enum-review_status")
        .expect("enum field in the detail view");
    assert!(
        enum_button["aria"]["label"]
            .as_str()
            .unwrap()
            .starts_with("Review status with a deliberately long winding wording (required): yes"),
        "{enum_button}"
    );
}

#[gpui::test]
fn field_choices_without_labels_keep_the_name(cx: &mut TestAppContext) {
    let machines = Machines::new();
    declare_field(
        &machines.root().join("own/project.toml"),
        "review_ready",
        None,
    );
    let mac = CadetService::new(machines.mac());
    mac.create_task("own", with_value("Local", "review_ready", "yes"), today())
        .unwrap();
    let mut desk = Desk::open(&machines, cx);
    desk.wait("the project's config", |view| {
        view.model()
            .project_snapshot("own")
            .is_some_and(|project| project.config.is_some())
    });
    let own = desk.read(|view| view.model().project_snapshot("own").unwrap().clone());
    assert_eq!(
        field_choices(std::slice::from_ref(&own), &[]),
        [FieldChoice {
            name: "review_ready".into(),
            label: "review_ready".into(),
            projects: vec!["own".into()],
        }]
    );
}

#[gpui::test]
fn a_served_labelled_project_stays_readable_and_editable_by_the_client(cx: &mut TestAppContext) {
    let machines = Machines::new();
    declare_field(
        &machines.root().join("work/project.toml"),
        "review_status",
        Some("Review status"),
    );
    let studio = CadetService::new(machines.studio());
    studio
        .create_task(
            "work",
            with_value("Served", "review_status", "yes"),
            today(),
        )
        .unwrap();

    let mut desk = Desk::with_source(&machines, cx);
    desk.wait_synced();
    show_field(&mut desk, "review_status");
    let served = desk.wait_task(WORK, "Served");

    desk.act(|view, window, cx| {
        view.push_detail(served.clone(), window, cx);
    });
    desk.wait("the detail editor", |view| view.detail_editor().is_some());
    let editor_label = desk.read(|view| {
        let editor = view.detail_editor().unwrap();
        editor
            .detail
            .config
            .fields
            .iter()
            .find(|def| def.name == "review_status")
            .unwrap()
            .display_name()
            .to_string()
    });
    assert_eq!(editor_label, "Review status");
    desk.keys("escape");

    let mac = CadetService::new(machines.mac());
    let detail = mac.load_task_detail(WORK, &served.uid).unwrap();
    let changes = cadet_app::TaskChanges {
        title: Some("Served and renamed".into()),
        ..cadet_app::TaskChanges::default()
    };
    mac.update_task(WORK, &served.uid, &detail.revision, changes, today())
        .unwrap();
    desk.act(|_, window, _| window.activate_window());
    desk.pass(Duration::from_secs(62));
    desk.wait("the renamed task", |view| {
        view.model().project_snapshot(WORK).is_some_and(|project| {
            project
                .tasks
                .iter()
                .any(|row| row.summary.title == "Served and renamed")
        })
    });
    let renamed = desk.wait_task(WORK, "Served and renamed");
    assert_eq!(
        row_label(&mut desk, &renamed),
        "WRK-1, Served and renamed, todo, Normal priority, Review status: yes"
    );
}
