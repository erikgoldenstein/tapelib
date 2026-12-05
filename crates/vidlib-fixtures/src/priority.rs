//! Run the calling thread at the lowest CPU and I/O priority, so an inventory of the live NAS
//! does not compete with anything else on it (PLAN.md 0.3: "low priority").
#![allow(unsafe_code)]

/// Lower the calling thread's CPU niceness to 19 and its I/O class to idle.
///
/// Both are per-thread on Linux, so every worker calls this itself. Failures are returned
/// so the caller can report them; they never stop the inventory.
pub fn lower_current_thread() -> Result<(), String> {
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
