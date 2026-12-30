#[allow(dead_code)]
#[path = "../tests/integration/support/mod.rs"]
mod support;
use cadet_desktop::{
    DesktopConfig, assets::CadetAssets, service::CadetService, state::NavTarget,
    window::CadetWindow,
};
use cadet_registry::{ProjectRename, Registry};
use gpui::{AnyWindowHandle, AppContext as _, Entity, VisualTestAppContext, px, size};
use gpui_component::Root;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{
    Machines,
    desk::{WORK, draft, form, today},
};

fn wait(
    cx: &VisualTestAppContext,
    view: &Entity<CadetWindow>,
    cond: impl Fn(&CadetWindow) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !cx.read(|cx| cond(view.read(cx))) {
        assert!(Instant::now() < deadline, "timed out waiting for the view");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn capture(
    cx: &mut VisualTestAppContext,
    view: &Entity<CadetWindow>,
    handle: AnyWindowHandle,
    dir: &Path,
    file: &str,
) {
    cx.advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    wait(cx, view, |w| {
        w.active_requests() == 0 && w.model().sources.iter().all(|source| !source.asking)
    });
    cx.update_window(handle, |_, window, cx| {
        window.refresh();
        let _ = window.draw(cx);
    })
    .unwrap();
    cx.capture_screenshot(handle)
        .unwrap()
        .save(dir.join(format!("{file}.png")))
        .unwrap();
}

fn main() {
    let dir = PathBuf::from(std::env::args_os().nth(1).expect("cargo run -p cadet-desktop --features gpui-platform/test-support --example capture_names -- <new-directory>"));
    std::fs::create_dir(&dir).unwrap();
    let machines = Machines::new();
    let service = CadetService::new(machines.mac());
    service.save_source(form(&machines), &|_| {}).unwrap();
    let mut reg = Registry::load_from(machines.mac()).unwrap();
    let worker = CadetService::new(machines.studio());
    worker
        .create_task("work", draft("Check the trail conditions"), today())
        .unwrap();
    let second = worker
        .create_task("work", draft("Prepare a route map"), today())
        .unwrap();
    worker
        .add_dependency("work", &second.created.uid, "WRK-1", today())
        .unwrap();
    worker
        .create_task("work", draft("Pack a first aid kit"), today())
        .unwrap();
    service
        .create_task("own", draft("Book the train"), today())
        .unwrap();
    service.load_project(WORK, today()).unwrap();
    let mut cx = VisualTestAppContext::with_asset_source(
        gpui_platform::current_platform(false),
        Arc::new(CadetAssets),
    );
    cx.update(gpui_component::init);
    let config = DesktopConfig {
        cadet_home: machines.mac(),
        enable_global_hotkeys: false,
        enable_watcher: false,
        watcher_poll_interval: None,
    };
    let mut slot = None;
    let handle: AnyWindowHandle = cx
        .open_offscreen_window(size(px(1060.), px(720.)), |window, cx| {
            let view = cx.new(|cx| {
                let mut view = CadetWindow::new(config, window, cx);
                view.set_today_override(Some(today()));
                view
            });
            slot = Some(view.clone());
            cx.new(|cx| Root::new(view, window, cx))
        })
        .unwrap()
        .into();
    let view = slot.unwrap();
    wait(&cx, &view, |w| {
        w.model()
            .project_snapshot(WORK)
            .is_some_and(|p| p.tasks.len() == 3)
            && w.active_requests() == 0
            && w.model().sources.iter().all(|source| !source.asking)
    });
    for (phase, key) in [("before", "WRK-2"), ("after", "TRAIL-2")] {
        if phase == "after" {
            reg.update(|reg| {
                reg.put_rename(
                    WORK,
                    &ProjectRename {
                        prefix: Some("TRAIL".into()),
                        name: Some("Trail guides".into()),
                    },
                )
            })
            .unwrap();
            cx.update_window(handle, |_, _, cx| {
                view.update(cx, |w, cx| w.request_refresh_workspace(cx))
            })
            .unwrap();
            wait(&cx, &view, |w| {
                w.model()
                    .project_snapshot(WORK)
                    .is_some_and(|p| p.tasks.iter().any(|r| r.summary.key.to_string() == key))
                    && w.active_requests() == 0
            });
        }
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |w, cx| {
                w.select_nav(NavTarget::Project(WORK.into()), window, cx);
            })
        })
        .unwrap();
        capture(&mut cx, &view, handle, &dir, &format!("list-{phase}"));
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |w, cx| {
                let row = w
                    .model()
                    .project_snapshot(WORK)
                    .unwrap()
                    .tasks
                    .iter()
                    .find(|row| row.summary.uid == second.created.uid)
                    .unwrap();
                w.push_detail(cadet_desktop::state::AppModel::task_ref(row), window, cx);
            })
        })
        .unwrap();
        wait(&cx, &view, |w| {
            w.detail_editor()
                .is_some_and(|e| e.detail.task.key.to_string() == key)
                && w.active_requests() == 0
        });
        capture(&mut cx, &view, handle, &dir, &format!("detail-{phase}"));
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |w, cx| w.open_add_prerequisite_picker(window, cx))
        })
        .unwrap();
        capture(&mut cx, &view, handle, &dir, &format!("picker-{phase}"));
        cx.simulate_keystrokes(handle, "escape escape");
        cx.run_until_parked();
    }
}
