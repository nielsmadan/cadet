use super::{Machines, TOKEN};
use cadet_desktop::DesktopConfig;
use cadet_desktop::menus::wire_menus;
use cadet_desktop::remote::{ProblemKind, Secret, SourceForm};
use cadet_desktop::service::{CadetService, CadetWorker, CreateDraft, TaskRef};
use cadet_desktop::window::{CadetWindow, MainWindowController};
use cadet_sources::AdapterRegistry;
use gpui::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Modifiers, Pixels, TestAppContext,
    VisualTestContext,
};
use gpui_component::Root;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub const WORK: &str = "studio/work";
pub const BASE: &str = "studio/base";

pub fn today() -> jiff::civil::Date {
    jiff::civil::date(2026, 8, 10)
}

pub fn form(machines: &Machines) -> SourceForm {
    SourceForm {
        name: "studio".into(),
        kind: "cadet".into(),
        url: machines.url(),
        account: None,
        token: Some(Secret::new(TOKEN)),
        token_env: None,
        projects: None,
        exclude: Vec::new(),
        replace: false,
    }
}

pub fn draft(title: &str) -> CreateDraft {
    CreateDraft {
        title: title.into(),
        ..Default::default()
    }
}

pub fn intern_selector(id: &str) -> &'static str {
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

pub struct Desk {
    pub view: Entity<CadetWindow>,
    pub cx: VisualTestContext,
}

impl Desk {
    pub fn open(machines: &Machines, cx: &mut TestAppContext) -> Self {
        Self::open_home(machines.mac(), cx)
    }

    pub fn open_home(cadet_home: std::path::PathBuf, cx: &mut TestAppContext) -> Self {
        Self::open_with_adapters(cadet_home, AdapterRegistry::default(), cx)
    }

    pub fn open_with_adapters(
        cadet_home: std::path::PathBuf,
        adapters: AdapterRegistry,
        cx: &mut TestAppContext,
    ) -> Self {
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let worker = CadetWorker::with_adapters(cadet_home.clone(), adapters);
        let config = DesktopConfig {
            cadet_home,
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let mut slot = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| {
                let mut win = CadetWindow::new_with_worker(config, Some(worker), window, cx);
                win.set_today_override(Some(today()));
                win
            });
            slot = Some(view.clone());
            Root::new(view, window, cx)
        });
        let handle: AnyWindowHandle = window.into();
        let mut desk = Self {
            view: slot.unwrap(),
            cx: VisualTestContext::from_window(handle, cx),
        };
        desk.wait("the local project", |w| {
            w.model().project_snapshot("own").is_some()
        });
        desk
    }

    // As the app starts, with its menus and their keys.
    pub fn open_app(machines: &Machines, cx: &mut TestAppContext) -> Self {
        cx.executor().allow_parking();
        cx.update(gpui_component::init);
        let config = DesktopConfig {
            cadet_home: machines.mac(),
            enable_global_hotkeys: false,
            enable_watcher: false,
            watcher_poll_interval: None,
        };
        let controller = cx.update(|cx| {
            let controller = MainWindowController::new(config, cx);
            controller.set_today_override(Some(today()));
            wire_menus(Rc::clone(&controller), cx);
            controller.open_or_focus(cx);
            controller
        });
        cx.run_until_parked();
        let mut desk = Self {
            view: controller.active_view().unwrap(),
            cx: VisualTestContext::from_window(cx.windows()[0], cx),
        };
        let mut last_tick = Instant::now();
        desk.wait_until("the projects", Duration::from_secs(25), |desk| {
            let (ready, locked) = desk.read(|w| {
                let own = w.model().project_snapshot("own");
                let ready = w.model().workspace_loaded
                    && w.active_requests() == 0
                    && own.is_some_and(|p| p.config.is_some());
                (ready, own.is_some_and(|p| p.lock_busy))
            });
            let now = Instant::now();
            if locked {
                desk.cx.executor().advance_clock(now - last_tick);
            }
            last_tick = now;
            ready && !locked
        });
        desk
    }

    // With the source already added and read once.
    pub fn with_source(machines: &Machines, cx: &mut TestAppContext) -> Self {
        let service = CadetService::new(machines.mac());
        service.save_source(form(machines), &|_| {}).unwrap();
        service
            .create_task(WORK, draft("first of work"), today())
            .unwrap();
        let mut desk = Self::open(machines, cx);
        desk.wait_synced();
        desk
    }

    pub fn wait(&mut self, what: &str, pred: impl Fn(&CadetWindow) -> bool) -> Duration {
        self.wait_for(what, Duration::from_secs(25), pred)
    }

    pub fn wait_for(
        &mut self,
        what: &str,
        limit: Duration,
        pred: impl Fn(&CadetWindow) -> bool,
    ) -> Duration {
        self.wait_until(what, limit, |desk| desk.read(&pred))
    }

    fn wait_until(
        &mut self,
        what: &str,
        limit: Duration,
        mut pred: impl FnMut(&mut Self) -> bool,
    ) -> Duration {
        let started = Instant::now();
        loop {
            self.cx.run_until_parked();
            if pred(self) {
                return started.elapsed();
            }
            assert!(
                started.elapsed() < limit,
                "timed out waiting for {what}: {}",
                self.describe()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn describe(&self) -> String {
        self.read(|w| {
            let model = w.model();
            let sources: Vec<_> = model
                .sources
                .iter()
                .map(|s| (&s.source.name, s.asking, &s.problem))
                .collect();
            let projects: Vec<_> = model
                .snapshot
                .projects
                .iter()
                .map(|p| (&p.project.id, p.tasks.len(), &p.remote, &p.error))
                .collect();
            format!(
                "sources {sources:?}, projects {projects:?}, toast {:?}",
                model.transient_toast
            )
        })
    }

    pub fn wait_synced(&mut self) {
        self.wait("both projects to be read", |w| {
            [WORK, BASE].iter().all(|id| {
                w.model()
                    .project_snapshot(id)
                    .is_some_and(|p| p.remote.as_ref().unwrap().synced_ms.is_some())
            }) && w.model().sources.iter().all(|state| !state.asking)
        });
        self.cx.run_until_parked();
    }

    pub fn act(
        &mut self,
        act: impl FnOnce(&mut CadetWindow, &mut gpui::Window, &mut gpui::Context<CadetWindow>),
    ) {
        let view = self.view.clone();
        self.cx
            .update(|window, cx| view.update(cx, |w, cx| act(w, window, cx)));
        self.cx.run_until_parked();
    }

    pub fn read<T>(&self, read: impl Fn(&CadetWindow) -> T) -> T {
        self.view.read_with(&self.cx, |w, _| read(w))
    }

    pub fn task(&self, project: &str, title: &str) -> TaskRef {
        self.read(|w| find(w, project, title).unwrap_or_else(|| panic!("no task `{title}`")))
    }

    pub fn wait_task(&mut self, project: &str, title: &str) -> TaskRef {
        self.wait(title, |w| find(w, project, title).is_some());
        self.task(project, title)
    }

    pub fn open_task(&mut self, task: &TaskRef) {
        let task = task.clone();
        let uid = task.uid.clone();
        self.act(move |w, window, cx| w.push_detail(task, window, cx));
        self.wait("the task to open", |w| {
            w.detail_editor()
                .is_some_and(|editor| editor.detail.task.uid.as_str() == uid)
        });
    }

    pub fn type_title(&mut self, title: &str) {
        self.act(|w, window, cx| {
            let input = w.detail_editor().unwrap().title_input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
        });
        self.cx.simulate_keystrokes("cmd-a");
        self.cx.simulate_input(title);
        self.cx.run_until_parked();
    }

    pub fn control_bounds(&mut self, id: &str) -> Option<Bounds<Pixels>> {
        self.cx.update(|window, cx| {
            window.refresh();
            let _ = window.draw(cx);
        });
        self.cx.debug_bounds(intern_selector(id))
    }

    pub fn wait_control(&mut self, id: &str) {
        self.wait_control_for("the control", id, Duration::from_secs(25));
    }

    pub fn wait_control_for(&mut self, what: &str, id: &str, limit: Duration) {
        self.wait_until(&format!("{what} (`{id}`)"), limit, |desk| {
            desk.control_bounds(id).is_some()
        });
    }

    pub fn wait_control_gone(&mut self, id: &str) {
        self.wait_until(&format!("`{id}` to go"), Duration::from_secs(25), |desk| {
            desk.control_bounds(id).is_none()
        });
    }

    pub fn click(&mut self, id: &str) {
        let bounds = self.control_bounds(id).expect(id);
        self.cx
            .simulate_click(bounds.center(), Modifiers::default());
        self.cx.run_until_parked();
    }

    pub fn typed_title(&mut self) -> String {
        let view = self.view.clone();
        self.cx.update(|_, cx| {
            let input = view.read(cx).detail_editor().unwrap().title_input.clone();
            input.read(cx).value().to_string()
        })
    }

    pub fn pass(&mut self, time: Duration) {
        self.cx.executor().advance_clock(time);
        self.cx.run_until_parked();
    }

    pub fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.cx.run_until_parked();
    }

    pub fn problem(&self, project: &str) -> Option<ProblemKind> {
        self.read(|w| {
            w.model()
                .remote_problem(project)
                .map(|problem| problem.kind)
        })
    }

    pub fn toast(&self) -> String {
        self.read(|w| w.model().transient_toast.clone().unwrap_or_default())
    }
}

pub fn find(w: &CadetWindow, project: &str, title: &str) -> Option<TaskRef> {
    let project = w.model().project_snapshot(project)?;
    let row = project
        .tasks
        .iter()
        .find(|row| row.summary.title == title)?;
    Some(cadet_desktop::state::AppModel::task_ref(row))
}

pub fn state_of(w: &CadetWindow, project: &str, title: &str) -> Option<String> {
    let project = w.model().project_snapshot(project)?;
    project
        .tasks
        .iter()
        .find(|row| row.summary.title == title)
        .map(|row| row.summary.state.clone())
}
