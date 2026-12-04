//! Stopping the running turn. Ctrl-C sets the flag; every wait checks it, and a blocked network read returns
//! because the handler is installed without SA_RESTART, so the read fails with EINTR instead of resuming.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

pub fn install_sigint() {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as *const () as usize;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

pub fn requested() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

/// Stops the running turn from another thread (the interactive session's Esc), as Ctrl-C does headless.
pub fn request() {
    CANCELLED.store(true, Ordering::SeqCst);
}

pub fn clear() {
    CANCELLED.store(false, Ordering::SeqCst);
}

/// Sleeps for `seconds` unless a cancel comes first; returns false when cancelled.
pub fn sleep(seconds: f64) -> bool {
    let until = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
    while Instant::now() < until {
        if requested() {
            return false;
        }
        std::thread::sleep((until - Instant::now()).min(Duration::from_millis(20)));
    }
    !requested()
}
