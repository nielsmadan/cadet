use std::rc::Rc;

use cadet_desktop::DesktopConfig;
use cadet_desktop::menus::wire_menus;
use cadet_desktop::window::MainWindowController;

fn main() {
    let config = DesktopConfig::from_env();

    gpui_platform::application()
        .with_assets(gpui_kit_assets::AllAssets)
        .run(move |cx| {
            gpui_component::init(cx);

            let controller = MainWindowController::new(config, cx);
            wire_menus(Rc::clone(&controller), cx);
            controller.open_or_focus(cx);

            cx.activate(true);
        });
}
