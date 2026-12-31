use crate::support::Machines;
use crate::support::desk::{Desk, WORK};
use gpui::TestAppContext;

fn stored_task(machines: &Machines, title: &str) -> Option<String> {
    machines
        .work_files()
        .into_iter()
        .find(|text| text.contains(title))
}

fn new_task_on_a_server_stores_the_default(machines: Machines, cx: &mut TestAppContext) {
    let config = machines.root().join("work/project.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "{text}\n[[fields]]\nname = \"size\"\ntype = \"enum\"\nvalues = [\"s\", \"m\"]\nrequired = true\ndefault = \"m\"\n"
        ),
    )
    .unwrap();
    let mut desk = Desk::with_source(&machines, cx);
    desk.act(|w, window, cx| {
        w.open_quick_create(window, cx);
        w.quick_create_view()
            .unwrap()
            .update(cx, |form, cx| form.select_project_by_id(WORK, window, cx));
    });

    desk.cx.simulate_input("Pack a lunch");
    desk.keys("cmd-enter");

    desk.wait("the task on the server", |_| {
        stored_task(&machines, "Pack a lunch").is_some()
    });
    let stored = stored_task(&machines, "Pack a lunch").unwrap();
    assert!(stored.contains("size: \"m\"\n"), "{stored}");
}

#[gpui::test]
fn queued_new_task_stores_the_default_of_a_required_field(cx: &mut TestAppContext) {
    new_task_on_a_server_stores_the_default(Machines::new(), cx);
}

#[gpui::test]
fn directly_sent_new_task_stores_the_default_of_a_required_field(cx: &mut TestAppContext) {
    new_task_on_a_server_stores_the_default(Machines::legacy(), cx);
}
