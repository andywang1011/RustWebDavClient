//! Minimal proof that `cpui-notify` can post a Windows toast from a process
//! that has no cpui window and no winit event loop.
//!
//! Run with the MSVC toolchain:
//!   cargo run --example headless_notify
//!   cargo run --example headless_notify -- 8   (keep the process alive for 8s)
//!
//! This example deliberately does not touch production code. It only wires
//! the one cpui piece the notification API asks for: a `Waker`.

use std::time::Duration;

use cpui_notify::{Notification, Notifications, Waker};

fn main() {
    let stay: u64 = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    // `Ui::waker()` is unavailable without a window. An empty closure is the
    // smallest stand-in: there is no frame to request, which is fine because
    // an error notice only needs to be displayed, not clicked.
    let waker = Waker::new(|| {});
    let notifications = match Notifications::new("RustWebDavClient", waker) {
        Ok(notifications) => notifications,
        Err(error) => {
            eprintln!("[FAIL] Notifications::new: {error}");
            std::process::exit(2);
        }
    };
    println!("[OK] Notifications::new succeeded without a GUI");
    println!("[INFO] permission = {:?}", notifications.permission());

    let notification = Notification::new("无 GUI 通知可行性测试")
        .body("这条通知来自没有窗口、没有事件循环的进程。")
        .show_in_front(true);
    match notifications.send("headless-notify-poc", notification) {
        Ok(()) => println!("[OK] send() accepted the toast"),
        Err(error) => {
            eprintln!("[FAIL] send(): {error}");
            std::process::exit(3);
        }
    }

    if stay > 0 {
        println!("[INFO] staying {stay}s; click the toast if you want to test the callback");
        std::thread::sleep(Duration::from_secs(stay));
        println!("[INFO] clicked = {:?}", notifications.clicked());
    }
    println!("[DONE] process exits now; the toast should remain until dismissed");
}
