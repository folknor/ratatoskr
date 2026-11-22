//! SIGINT/SIGTERM as a polled flag.
//!
//! `brokkr run` forwards SIGTERM to this tool (then SIGKILLs after 1.5 s);
//! a terminal Ctrl-C delivers SIGINT. Every child we spawn lives in its own
//! process group, so neither signal reaches it directly: the wait loops poll
//! [`requested`] and stop the child's group themselves.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    // Only an atomic store: async-signal-safe.
    REQUESTED.store(true, Ordering::SeqCst);
}

/// Install the handlers. Call once at startup.
pub(crate) fn install() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signum in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: a zeroed sigaction with an async-signal-safe handler and an
        // empty mask is a valid argument; the old action is not needed.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler;
            libc::sigemptyset(&raw mut action.sa_mask);
            action.sa_flags = libc::SA_RESTART;
            libc::sigaction(signum, &raw const action, std::ptr::null_mut());
        }
    }
}

/// Whether SIGINT or SIGTERM has arrived.
pub(crate) fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

/// Send `signum` to the process group led by `pid`. Errors (group already
/// gone) are ignored.
pub(crate) fn signal_group(pid: u32, signum: libc::c_int) {
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };
    // SAFETY: kill(2) with a negative pid targets a process group; it has no
    // memory-safety preconditions.
    unsafe {
        libc::kill(-pgid, signum);
    }
}
