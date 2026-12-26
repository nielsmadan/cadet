use std::rc::Rc;

use cadet_desktop::DesktopConfig;
use cadet_desktop::app_identity::{set_app_name, set_dock_icon};
use cadet_desktop::assets::CadetAssets;
use cadet_desktop::menus::wire_menus;
use cadet_desktop::window::MainWindowController;

fn main() {
    set_app_name("Cadet");
    let config = DesktopConfig::from_env();

    gpui_platform::application()
        .with_assets(CadetAssets)
        .run(move |cx| {
            gpui_component::init(cx);
            set_dock_icon();

            let controller = MainWindowController::new(config, cx);
            wire_menus(Rc::clone(&controller), cx);
            controller.open_or_focus(cx);

            cx.activate(true);
        });
}
