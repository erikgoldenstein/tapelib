//! The only unsafe code in this crate: thin wrappers over Linux system calls.
//!
//! Run the calling thread at the lowest CPU and I/O priority, so an inventory of the live NAS
//! does not compete with anything else on it (PLAN.md 0.3: "low priority").
#![allow(unsafe_code)]

/// Lower the calling thread's CPU niceness to 19 and its I/O class to idle.
///
/// Both are per-thread on Linux, so every worker calls this itself. Failures are returned
/// so the caller can report them; they never stop the inventory.
pub fn lower_current_thread_priority() -> Result<(), String> {
    let mut problems = Vec::new();

    // SAFETY: setpriority with PRIO_PROCESS and who = 0 only changes the calling thread's
    // niceness; it takes no pointers.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    if rc != 0 {
        problems.push(format!("setpriority: {}", std::io::Error::last_os_error()));
    }

    #[cfg(target_os = "linux")]
    {
        const IOPRIO_WHO_PROCESS: libc::c_long = 1;
        const IOPRIO_CLASS_IDLE: libc::c_long = 3;
        const IOPRIO_CLASS_SHIFT: libc::c_long = 13;
        // SAFETY: ioprio_set takes only integers; who = 0 means the calling thread.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_ioprio_set,
                IOPRIO_WHO_PROCESS,
                0 as libc::c_long,
                IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT,
            )
        };
        if rc != 0 {
            problems.push(format!("ioprio_set: {}", std::io::Error::last_os_error()));
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// The kernel's view of whether the system clock is disciplined by NTP (`ntp_adjtime`, read
/// only), as chrony/ntpd/timesyncd leave it.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct ClockSync {
    /// False when the kernel reports `TIME_ERROR` / `STA_UNSYNC`.
    pub synchronized: bool,
    /// Estimated error in microseconds, as last set by the NTP daemon.
    pub est_error_us: i64,
    /// Maximum error in microseconds.
    pub max_error_us: i64,
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn kernel_clock_sync() -> Option<ClockSync> {
    // SAFETY: timex is plain data; zeroed with modes = 0 makes ntp_adjtime a pure read.
    let mut tx: libc::timex = unsafe { std::mem::zeroed() };
    // SAFETY: tx is a valid, exclusively borrowed timex for the duration of the call.
    let state = unsafe { libc::ntp_adjtime(&raw mut tx) };
    if state < 0 {
        return None;
    }
    Some(ClockSync {
        synchronized: state != libc::TIME_ERROR && tx.status & libc::STA_UNSYNC == 0,
        est_error_us: tx.esterror,
        max_error_us: tx.maxerror,
    })
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn kernel_clock_sync() -> Option<ClockSync> {
    None
}
