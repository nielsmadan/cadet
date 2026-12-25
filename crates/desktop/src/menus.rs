use std::rc::Rc;

use gpui::{Action, App, KeyBinding, Menu, MenuItem, OsAction, actions};
use gpui_component::input::{Copy, Cut, Paste, SelectAll};

use crate::window::MainWindowController;

actions!(
    cadet_menu,
    [
        Quit,
        CloseWindow,
        MinimizeWindow,
        CycleTheme,
        OpenPreferences,
        NewTask,
        Refresh
    ]
);

// Keys first: a menu item shows the key that is bound when the menus are set.
pub fn wire_menus(controller: Rc<MainWindowController>, cx: &mut App) {
    let bind = |keys, action: Box<dyn Action>, cx: &App| {
        KeyBinding::load(keys, action, None, false, None, cx)
    };
    let keys = [
        bind("secondary-w", Box::new(CloseWindow), cx),
        bind("secondary-q", Box::new(Quit), cx),
    ];
    cx.bind_keys(keys.into_iter().flatten());
    cx.set_menus(vec![
        Menu {
            name: "Cadet".into(),
            items: vec![
                MenuItem::action("Preferences…", OpenPreferences),
                MenuItem::separator(),
                MenuItem::action("Quit Cadet", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("New Task…", NewTask),
                MenuItem::separator(),
                MenuItem::action("Close Window", CloseWindow),
            ],
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Cut", Cut, OsAction::Cut),
                MenuItem::os_action("Copy", Copy, OsAction::Copy),
                MenuItem::os_action("Paste", Paste, OsAction::Paste),
                MenuItem::separator(),
                MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Refresh", Refresh),
                MenuItem::separator(),
                MenuItem::action("Cycle Theme", CycleTheme),
            ],
            disabled: false,
        },
        Menu {
            name: "Window".into(),
            items: vec![
                MenuItem::action("Minimize", MinimizeWindow),
                MenuItem::action("Close Window", CloseWindow),
            ],
            disabled: false,
        },
    ]);

    let ctrl_theme = Rc::clone(&controller);
    cx.on_action(move |_: &CycleTheme, cx| {
        ctrl_theme.with_main_window(cx, |this, window, cx| this.cycle_theme(window, cx));
    });

    let ctrl_prefs = Rc::clone(&controller);
    cx.on_action(move |_: &OpenPreferences, cx| {
        ctrl_prefs.with_main_window(cx, |this, _, cx| this.open_preferences(cx));
    });

    let ctrl_new = Rc::clone(&controller);
    cx.on_action(move |_: &NewTask, cx| {
        ctrl_new.trigger_quick_capture(cx);
    });

    let ctrl_refresh = Rc::clone(&controller);
    cx.on_action(move |_: &Refresh, cx| {
        ctrl_refresh.with_main_window(cx, |this, _, cx| this.request_refresh_workspace(cx));
    });

    let ctrl_close = Rc::clone(&controller);
    cx.on_action(move |_: &CloseWindow, cx| ctrl_close.close_active_window(cx));

    cx.on_action(|_: &MinimizeWindow, cx| {
        if let Some(handle) = cx.active_window() {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.minimize_window());
            });
        }
    });

    cx.on_action(move |_: &Quit, cx| controller.quit(cx));
}
