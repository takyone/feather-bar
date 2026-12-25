mod accessibility;
mod app;
mod config;
mod floating_panel;
mod native_hider;
mod option_drag;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

fn main() {
    let mtm = MainThreadMarker::new().expect("FeatherBar must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let _controller = app::FeatherBarController::new(mtm);
    app.run();
}
