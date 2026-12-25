use super::desk::Desk;
use cadet_desktop::shortcuts::WindowCommand;
use cadet_desktop::views::sources::SourcesView;
use gpui::{Entity, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, VisualTestContext};
use std::time::{Duration, Instant};

pub struct Preferences {
    pub view: Entity<SourcesView>,
    pub cx: VisualTestContext,
}

impl Preferences {
    pub fn open(desk: &mut Desk, cx: &mut TestAppContext, command: WindowCommand) -> Self {
        desk.act(|w, window, cx| w.dispatch_window_command(command, Some(window), cx));
        let settings = desk
            .read(|w| w.settings_view())
            .expect("Preferences to open");
        let view = settings.read_with(&desk.cx, |settings, _| settings.sources_view().clone());
        let main = desk.cx.update(|window, _| window.window_handle());
        let handle = cx
            .read(|cx| cx.windows())
            .into_iter()
            .find(|handle| *handle != main)
            .unwrap();
        Self {
            view,
            cx: VisualTestContext::from_window(handle, cx),
        }
    }

    pub fn keys(&mut self, keys: &str) {
        self.cx.simulate_keystrokes(keys);
        self.cx.run_until_parked();
    }

    // A button is clicked when the key comes up again.
    pub fn press_enter(&mut self) {
        let keystroke = Keystroke::parse("enter").unwrap();
        self.cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        self.cx.simulate_event(KeyUpEvent { keystroke });
        self.cx.run_until_parked();
    }

    pub fn type_text(&mut self, text: &str) {
        self.cx.simulate_input(text);
        self.cx.run_until_parked();
    }

    pub fn form_error(&self) -> Option<String> {
        self.view.read_with(&self.cx, |view, _| {
            view.editor().and_then(|editor| editor.error.clone())
        })
    }

    pub fn is_editing(&self) -> bool {
        self.view
            .read_with(&self.cx, |view, _| view.editor().is_some())
    }

    pub fn wait(&mut self, what: &str, pred: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        loop {
            self.cx.run_until_parked();
            if pred(self) {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
