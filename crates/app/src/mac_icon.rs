//! macOS Dock icon for development builds.
//!
//! `cargo run` produces an ad-hoc executable without a bundled `.app`/`Info.plist`, so AppKit
//! falls back to a generic executable icon. Build the same icon the release bundle uses and
//! apply it to `NSApplication` at startup, keeping the Dock and Cmd-Tab switcher recognizable.

#[cfg(target_os = "macos")]
pub fn install() {
    use objc2::class;
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject};

    const ICON_PNG: &[u8] = include_bytes!("../assets/icon/teams-fast-256.png");

    // SAFETY: called on the main thread after GPUI has initialized NSApplication.
    unsafe {
        let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if app.is_null() {
            return;
        }
        let data_class = AnyClass::get(c"NSData").map(|class| class as *const AnyClass);
        let image_class = AnyClass::get(c"NSImage").map(|class| class as *const AnyClass);
        let (Some(data_class), Some(image_class)) = (data_class, image_class) else {
            return;
        };
        let bytes = ICON_PNG.as_ptr().cast::<std::ffi::c_void>();
        let length = ICON_PNG.len();
        let data: *mut AnyObject =
            msg_send![data_class, dataWithBytes: bytes, length: length];
        if data.is_null() {
            return;
        }
        let image: *mut AnyObject = msg_send![image_class, alloc];
        let image: *mut AnyObject = msg_send![image, initWithData: data];
        if image.is_null() {
            return;
        }
        let _: () = msg_send![app, setApplicationIconImage: image];
    }
}

#[cfg(not(target_os = "macos"))]
pub fn install() {}
