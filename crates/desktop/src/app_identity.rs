#[cfg(target_os = "macos")]
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");

// Unbundled binaries have no Info.plist, so the menu bar name and Dock icon are set at runtime.
#[cfg(target_os = "macos")]
pub fn set_app_name(name: &str) {
    use objc2::msg_send;
    use objc2::runtime::NSObjectProtocol;
    use objc2::{ClassType, MainThreadMarker};
    use objc2_foundation::{NSBundle, NSMutableDictionary, NSString};

    if MainThreadMarker::new().is_none() {
        return;
    }
    let Some(info) = NSBundle::mainBundle().infoDictionary() else {
        return;
    };
    if !info.isKindOfClass(NSMutableDictionary::<NSString, NSString>::class()) {
        return;
    }
    let value = NSString::from_str(name);
    let key = NSString::from_str("CFBundleName");
    let _: () = unsafe { msg_send![&*info, setObject: &*value, forKey: &*key] };
}

#[cfg(target_os = "macos")]
pub fn set_dock_icon() {
    use objc2::AllocAnyThread;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let data = NSData::with_bytes(APP_ICON_PNG);
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    unsafe { app.setApplicationIconImage(Some(&image)) };
}

#[cfg(not(target_os = "macos"))]
pub fn set_app_name(_name: &str) {}

#[cfg(not(target_os = "macos"))]
pub fn set_dock_icon() {}
